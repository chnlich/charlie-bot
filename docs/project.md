# CharlieBot Project Specification

## 1. Project Overview & Objectives
**CharlieBot** is a system designed to coordinate and manage multiple **Claude Code** instances (Workers) to complete complex tasks. The primary interface is a responsive Web UI for desktop and mobile access. The server and the `charliebot` CLI are the Rust release under `rust/crates/`.

### 1.1 Objectives
- **Agent Orchestration**: A **Master Agent** (running as a Claude Code session) manages and coordinates Worker instances via a CLI delegation workflow.
- **Task Delegation**: Master delegates coding tasks to Workers that run in isolated git worktrees; a separate Review Agent automatically verifies and merges the work.
- **Rust server and CLI**: both run from `rust/crates/`, the server as `charliebot-server` and the CLI as the `charliebot` binary built beside it.

---

## 2. Technical Stack
- **Language**: Rust (`rust/crates/`, axum and tokio) for the server and the CLI
- **Master Agent**: Claude Code session (pluggable backends)
- **Worker Agent**: Claude Code (local CLI invocation, non-interactive mode)
- **Backend**: the Rust server (`charliebot-server`, entry point `rust/crates/app/server/src/main.rs`), WebSockets for real-time streaming, tokio for concurrency
- **Frontend**: vanilla JS + Tailwind CSS, served by the Rust server's static mounts (`rust/crates/infra/compat/src/static_files.rs`)
- **Storage**: JSON for state/data, YAML for configuration

---

## 3. Directory Structure

### 3.1 Home Directory (`~/.charliebot/` or `CHARLIEBOT_HOME`)
All instance-specific data (configs, sessions, memory) is stored here.

`CHARLIEBOT_HOME` selects which one: unset gives `~/.charliebot`, and a set value (absolute
or `~`-prefixed; relative is rejected) gives a separate profile, seeded on first use. Several
profiles run side by side on one host, each with its own port in its own `config.yaml`. The
home path is resolved once per side, `charliebot_home_dir()` in `rust/crates/infra/core/src/home.rs`;
every other path derives from `CharlieBotConfig.charliebot_home`. One raw read of the variable
sits outside them: the web terminal's profile check (`rust/crates/features/terminal/src/terminal.rs`). A tmux
pane inherits the tmux server's environment rather than the server process's, so the terminal
checks whether a profile is set and passes the resolved home to new panes explicitly.

```text
~/.charliebot/
├── config.yaml          # Structure settings in sections; workspace_dirs list
├── credentials.yaml     # Secrets (API keys, tokens), section → key
├── memory/             # Labeled-entry memory store (local git repo)
│   ├── entries/<topic>/<slug>.md   # canonical entries (one fact per file)
│   ├── topics                       # controlled topic vocabulary
│   └── staging/                     # candidate entries (.gitignore'd)
└── sessions/            # Session directories
    └── {session_uuid}/
        ├── metadata.json      # Session info (name, status, timestamps)
        └── data/              # Session-level JSON data
            └── runs/              # Run directories
                └── {run_id}/
                    ├── metadata.json    # Run record (identity, backend, status, timestamps)
                    ├── task_spec.md     # The run's pinned task-spec body
                    ├── events.jsonl     # The run's translated transport events
                    ├── agent.raw.ndjson # The CLI's raw stream
                    └── agent.stderr.log # The CLI's stderr
```

**Worktrees** are stored under `worktree_dir` (config, default `~/worktrees`), one directory per
thread branch — the directory name is the branch name with `/` replaced by `-`:

```text
<worktree_dir>/
└── charliebot-task-{ts}-{id}/      # Thread worktree (isolated branch `charliebot/task-{ts}-{id}`)
```

**Notes:**
- Individual Worker logs are in `data/runs/{run_id}/`: the raw-log spawn writes `agent.raw.ndjson` (the
  CLI's stream) plus `agent.stderr.log`; the pipe transports write `stdout.log` plus `stderr.log`;
  `events.jsonl` holds the translated events.
- The `run_log_compaction` cron handler replaces those two log files with `<name>.zst` once the run's record
  holds an end at least 24 hours old. Metadata refs keep the plain names, and readers resolve each name through
  `charliebot_store::run_logs`, which opens the plain file or the `.zst` and yields the decompressed bytes.
- `workspace_dirs`: Config option (`config.yaml`) listing workspace directories to scan for git projects. The diff page's repo picker lists the discovered projects.

### 3.2 Repository Code Structure (Stateless)
```text
charlie-bot/
├── rust/crates/        # The Rust server and CLI crates; the server's entry point is app/server
├── web/                # The whole frontend: templates/, static/, features/, backends/, tests/ and the
│                       # frontend web/package.json and web/tailwind.config.js, plus the events viewer's own
│                       # build in web/tailwind.events.config.js
├── configs/            # Default templates and examples
├── dev/                # Repository maintenance: git hooks, checks, the CSS build and the improve prompts
├── docs/               # This specification and the design documents
├── scripts/            # Operator scripts
└── skills/, prompts/   # Agent skills and prompts
```

---

## 4. Core Architecture

### 4.1 Agent Roles
| Role | Type | Responsibilities |
|------|------|------------------|
| **Master Agent** | Claude Code session (`rust/crates/runtime/tasks/src/master_run.rs`) | User interaction, high-level planning, delegating coding tasks to Workers, reviewing combined worker+reviewer results. Runs as a persistent Claude Code subprocess with `--resume` support across messages. Can use any configured backend. |
| **Worker Agent** | Claude Code CLI (`rust/crates/runtime/tasks/src/worker.rs`) | Code analysis, implementation, file editing, git operations, testing. Runs in an isolated git worktree on a dedicated branch. Told NOT to rebase/merge/remove the worktree — a reviewer handles that. |
| **Review Agent** | Claude Code CLI (same run loop as the Worker, `rust/crates/runtime/tasks/src/review.rs`) | Automatically spawned after a Worker succeeds. Reviews the diff, fixes issues, rebases onto the remote base, and pushes the branch to the base (git rejects a non-fast-forward push). Prefers a selectable backend outside the work and earlier work-run backends, then tries the writer first when no such backend is available. |

**Backend Abstraction**: Workers and Master use a pluggable `AgentBackend` trait (`rust/crates/runtime/services/src/hooks.rs`). Each backend package's `register()` hands the registry a `BackendTypeRegistration` (`registry.backend_type` in `rust/crates/runtime/services/src/hooks.rs`) that carries its type string, option model and factory, and the registry builds each `BackendOption.type` through that factory; config loading parses each `backends.options[]` entry through the option models each backend's `options.rs` holds. Backend selection is configured via `backends.options`, `backends.pools` and `backends.calls` in `config.yaml`.

**Turn Contributions**: Feature packages add to a master turn through the registry's `TurnContribution` trait (`rust/crates/runtime/services/src/hooks.rs`): a package registers a `TurnContribution` from its `register()`, and the turn path (instruction build, queue, run, session funnel, chat aggregator) asks every registered contribution at its own step and names no feature. The chat-threads, cron, Discord, memory, Slack and voice packages register one each.

### 4.2 Session & Thread Model
- **Session**: Represents a project/workspace. Each Session has:
  - A `cc_session_id` for resuming the Master Agent's Claude Code conversation
  - Multiple Threads (concurrent Workers and Reviewers)

- **Thread**: Represents a single Worker or Reviewer task. Each Thread has:
  - Its own isolated Git branch (e.g., `charliebot/task-{timestamp}-{id}`)
  - A dedicated worktree directory
  - Metadata fields: `branch_name`, `repo_path`, `worktree_path`, `backend`, `model`, `context`
  - Reviewer-specific field: `tried_backends` (for retry tracking)

### 4.3 Git Isolation Strategy
- **Thread Branch Isolation**: Each Worker operates on its own branch in an isolated git worktree to prevent conflicts
- **Reviewer Merge-Back**: The review run lands the implement task with `charliebot land` after its clean verdict; that landing rebases the branch onto the base, writes it to the base, and then reads CI on the written commit: a failure that the parent commit does not share, and that the newest main commit still fails, fails the landing `ci-failed`, and the writing task fixes it. The work run's own `charliebot land` call is refused (`rust/crates/runtime/tasks/src/landing_caller.rs`). A task whose spec declares `## Delivery` with `- branch` does not land: the same call publishes the reviewed task branch, records `approved-not-landed`, and the task completes on that commit, with the call writing nothing to the base (`rust/crates/runtime/tasks/src/delivery_mode.rs`, `branch_delivery.rs`).
- **Worktree Cleanup**: The executor removes the worktree once the task actually delivers; failed, blocked and unproven outcomes keep it, and `keep_worktree` pins it. Whatever the outcome, the worktree's `rust/target` build directory goes when its last run ends and no other run of it is queued or running (`rust/crates/runtime/tasks/src/worktree_target.rs`); a work run's review run keeps it to reuse the build

---

## 5. Core Workflows

### 5.1 Delegation Workflow
The Master Agent delegates coding tasks to Workers via the CLI delegate command:

1. **Task Delegation** (Master → Worker):
   - User submits request via Web UI chat
   - Master Agent (Claude Code session) decides to delegate a coding task
   - Master calls `charliebot delegate --repo /path --base-branch main --task-spec-file <file> --keep-worktree 0` (`rust/crates/app/cli/src/commands/delegate.rs`); session identity comes from the `CHARLIEBOT_SESSION_ID` the server writes into the master process, with cwd as the fallback when it is absent
   - The CLI POSTs to `/api/internal/delegate`, which creates the worker task-tree child and registers its first work Run (`delegate_task_tree` in `rust/crates/runtime/tasks/src/routes.rs`); the tree's executor launches it (`execute_run` in `rust/crates/runtime/tasks/src/execution.rs`)

2. **Worker Execution** (Phase 1 — Implement):
   - Spawner creates an isolated git worktree on a new branch (`charliebot/task-{ts}-{id}`)
   - Worker receives a prompt with session info, worktree instructions, and the task description
   - Worker is explicitly told: "Do NOT rebase, merge, or remove the worktree. A reviewer will handle that."
   - Worker implements the task, commits changes, and exits
   - Events are streamed via WebSocket and persisted to `events.jsonl`

3. **Review** (Phase 2 — Automatic on Worker Success):
   - On successful work-run completion, `maybe_spawn_review` (`rust/crates/runtime/tasks/src/execution.rs`) registers a review Run on the same task and launches it, picking the reviewer backend with `select_reviewer_backend` (`rust/crates/runtime/tasks/src/review.rs`). A review that checks screenshots picks only a backend that reads images: each backend type declares how it reads them (`ReviewImageReads` in `BackendTraits`), and a compatible option's `enable_review_image_reads` turns its reads on
   - The reviewer prefers a selectable backend outside the work and earlier work-run backends, using `backends.calls.review` or the route fallback
   - Reviewer reads session conversation + worker log for context, then:
     - Reviews `git diff base_branch...branch_name`
     - Fixes any issues found, commits fixes
     - Lands the branch with `charliebot land`, which rebases it onto the base, writes it to the base, and then reads CI on the written commit (see the landing record's `ci-failed` and `new_failures`)
   - If the reviewer **fails**, it retries with the next selectable backend while keeping failed reviewers excluded. If no preferred backend is selectable, it tries the writer first, then another backend already used by the worker session.

4. **Master Trigger on Completion**:
   - After review completes (success or all retries exhausted), the master agent is triggered via `trigger_master()` with a combined summary of worker + reviewer results
   - If the worker itself failed (no review spawned), the master is triggered immediately with the worker's summary
   - The master can then inform the user and decide on follow-up actions

5. **Thread Metadata Tracking**:
   - `tried_backends`: Tracks which backends have been attempted for reviewer retries
   - `branch_name`, `worktree_path`, `repo_path`: Git isolation state
   - `backend`, `model`: Which LLM backend/model was used

### 5.2 Plan Registry (Draft, Approve, Delegate)
For complex tasks, the master plans before building; the plan registry keeps that lifecycle:

- **Draft & present**: The master drafts the plan as an HTML artifact (`artifacts/plan_NN.html`, grammar in `prompts/plan_template.html`) and registers it with `charliebot plan present --file <artifact> --title <title>` (the CLI command `rust/crates/features/artifacts/src/cli/plan.rs` over the server's `present` verb in `rust/crates/features/artifacts/src/plan_verbs.rs`). `charliebot plan amend --file <artifact> --note <why>` appends the next version (trigger: `auto_amend` or `feedback`).
- **Review**: The plan renders in the web Plans panel with a version switcher, a diff toggle against the predecessor, and block-anchored comments (`web/features/artifacts/static/plan-panel.js`).
- **Approve**: After the plan's Improve round and verify, the parent node or the root line approves it; `charliebot plan approve` records the approval against the latest version. The runtime gate (`rust/crates/runtime/store/src/task_tree.rs`, `check_task_authorization` and `runtime_gate`) admits `/delegate` and `/improve` when the calling node is an open manager and every ancestor on its task chain is open.
- **Close**: `charliebot plan close --plan N --as superseded|abandoned|completed` terminates the lineage.

---

## 6. Memory & Knowledge Management

### 6.1 Labeled-Entry Memory Store
A local git repo at `$CHARLIEBOT_HOME/memory/` holds one durable fact or rule set per file under
`entries/<topic>/<slug>.md`, tagged by `scope`/`topic`/`audience` in a restricted front matter.

| Path | Purpose | Access Pattern |
|------|---------|----------------|
| **memory/entries/** | Canonical entries (user preferences, host facts, master guidance) | Resident topics injected in full at master spawn; topic-matched entries at worker spawn; queryable mid-session via `charliebot memory query` |
| **memory/staging/** | Candidate entries proposed by sessions | Written by `charliebot memory add`; never auto-merged; admitted only via user-approved curation diffs |

### 6.2 Context Management Strategies
- **Master Layer**: Conversation summarization (compress early history, keep last ~10 turns); hierarchical context (System > Session Summary > Recent Dialogue > Retrieved snippets)
- **Worker Layer**: Task decomposition; file scoping via the task spec (explicitly limit focus to relevant modules)

---

## 7. User Interface

### 7.1 Web UI Layout
- **Sessions (Sidebar)**: Multi-channel organization (like Slack). Each session = separate project/context.
- **Session row indicators**: activity spinner, delegated-work gear, queued clock, unread and subtree-unread dots,
  pending-trigger bell, pending-plan icon, solid orange square for a session's Waiting on you items, and an outlined
  orange square on folded rows above them.
- **Chat Interface**: Main area for Master Agent interaction (ChatGPT-like).
- **Threads (Sub-Agents)**: Nested under sessions. Each thread = Claude Code Worker task. Users can drill down to view status/logs.

### 7.2 Voice Input (Push-to-Talk)
**Workflow**:
1. User presses/clicks button to start recording
2. Presses/clicks again to stop and send
3. Audio uploaded to backend
4. **Online transcription** sends the complete recording through the selected backend (`gemini`, `muse` or `openai_realtime`; `voice.default_backend` when the request names none). Each protocol's model, endpoint and credential come from its `voice.backends.<id>` entry. `openai_realtime` speaks the OpenAI Realtime transcription format to any server that implements it and streams the audio live. It sends the configured vocabulary as the transcription prompt and, when exactly one language is configured, that language as the transcription language; the server decides whether to use them. No speech model runs on the server.
5. Transcription displayed in UI first
6. Passed to Master with a note: the displayed message stays verbatim, the web client sends the message with `input_mode: "voice"`, and the voice package's turn contribution (`rust/crates/features/voice/src/turn.rs`) opens the prompt's copy of the message with the fixed voice note (`VOICE_NOTE`)

---

## 8. Communication & Monitoring

### 8.1 Real-Time Streaming
- **WebSockets**: Stream PTY output and live events directly to the frontend; the browser never consumes SSE (SSE parsing exists only server-side, for upstream LLM streams)
- **HTTP GET**: Used for loading historical logs (non-real-time)
- **Persistence**: Worker state is flushed to disk in real-time; Master can resume after restart

### 8.2 JSON Stream Monitoring
Workers run with `--output-format stream-json --verbose`, so the raw NDJSON log (`agent.raw.ndjson`)
holds the CLI's stream. The lines are `assistant` events carrying `message.content` blocks
(`text`, `thinking`, `tool_use`), `user` tool-result wrappers, and a final `result`.
`AgentBackend.translate_event` (the `translate` method on `AgentBackend` in `rust/crates/runtime/services/src/hooks.rs`, driven by the runner in `rust/crates/runtime/agents/src/runner.rs`) turns each line into the events that
land in `events.jsonl` and the WebSocket stream: the Anthropic-endpoint backends (cc-claude,
cc-anthropic-compatible, cc-openai-compatible) pass lines through unchanged; the other backends translate their
native streams into CC-compatible events with per-backend vocabularies (codex, for one, emits
`thinking` and `file_write`).
The WebSocket carries a shaped copy, not the event itself: `socket_frames` (`rust/crates/runtime/store/src/streaming.rs`) sends `master_done` and `result` with only the fields the page reads, draws the round separator from `master_done`, and folds each streamed-draft commit into the next frame of its event. It leaves out the raw `agent_message`, `turn_hooks` and `session_attached` events: their text reaches the page as message frames, or the page does not read them. It also leaves out a message frame's `from_session` id, as the page names the sender by `from_session_name`. `data/chat_events.jsonl` keeps the full events.
A raw log that stops growing while the process is still alive is what the server reports as stuck
(the no-output silence report); thinking in progress is the `thinking` content.

---

## 9. Error Handling & Resilience

### 9.1 Model Fallback
- Multiple backends configured via `backends.options` in `config.yaml` (see that file for the current list)
- `backends.calls` names the option or pool that each internal call class runs on (worker, improve, verify, review, cold_read, probe, autoname, triage, thread, new_session, improve_review, compaction, web_search, judge, rule_text_judge); a pool id takes the next selectable member under the pool's rule, and a member whose quota runs out cools until its reset, or 30 minutes when none is named, and a worker interrupted by quota continues on the next member (`rust/crates/runtime/agents/src/backend_pool.rs`). The four call classes added last take a fixed shape, checked at load: `improve_review` takes an option or a pool, `compaction` one cc-claude option, `web_search` and `judge` one option with an `api_base` and a `credential`, and `judge` never a pool. An unset key is not a fallback: each caller refuses and names the key, except `rule_text_judge`, whose full page check prints its marked blocks as not judged and continues. `charliebot backend resolve --call <class>|--backend <id>` prints the option the server picks, without its key, and `charliebot backend run` runs that option once in the current directory (`rust/crates/runtime/agents/src/call_resolve.rs`, `rust/crates/runtime/agents/src/backend_run.rs`). `charliebot backend run --resume <option>:<session>` continues the session that a failed run's `resume handle` line names, on that option, with the task file's text as the next prompt; the option's type resumes through its registered `ResumeStyle`, and a type with no resume path refuses by name
- Failed reviewers stay excluded from retries for the same work run; review is blocked only when no candidate backend is selectable

### 9.2 Rebase Conflict Handling
- The Review Agent rebases the worker branch onto the base branch before merging
- If the rebase fails (conflicts), the reviewer attempts to resolve them as part of its review
- If unresolvable, the review fails and retries with the next selectable backend that has not already failed this review

---

## 10. Development Guidelines

### 10.1 Code Style
- **Standard**: Google Code Style (2-space indent, 120 column limit for other code), applied to the Rust code by rustfmt
  (`rust/rustfmt.toml`): Rust width is 100 columns. A crate with a legacy `rustfmt.toml` is migrated by deleting it and
  formatting that crate.
- **Rust**: CI (`.github/workflows/ci.yml`) runs `cargo clippy --all-targets --locked -- -D warnings` and
  `cargo fmt --check` from `rust/` on every pull request and push

### 10.2 Worker Instructions
Each worker and reviewer launch writes its managed instructions to `harness_instructions.md` in its Run directory
(`HARNESS_INSTRUCTIONS_NAME`, `rust/crates/runtime/tasks/src/worker.rs`). The text is the run's `PromptSnapshot.instructions_text`
(`rust/crates/runtime/tasks/src/prompts/snapshot.rs`): the worker role rules from `prompts/worker.md`, `review_rules_text`
(`rust/crates/runtime/tasks/src/review_text.rs`) for reviewers, and the memory block. The worktree is never written, so the checked-out
repo's own guide files stay in effect for the agent. Each backend passes the instructions on every launch,
including a resumed run and a pool relay:

- Claude Code: `--append-system-prompt-file <run dir>/harness_instructions.md`.
- charlie-code: `--instructions-file <run dir>/harness_instructions.md`.
- Codex: `--profile <name>`, whose per-run `$CODEX_HOME/<name>.config.toml` sets `developer_instructions` to the
  text, and `-c project_doc_fallback_filenames=["CLAUDE.md"]`.
- OpenCode: the base class frames the text into the prompt.
- Devin: the framed text goes into the prompt file that `--prompt-file` names, in the run's log directory.

A run on a repository starts in its worktree root, so its CLI can read that repository's guide and skills from there;
a run without a repository starts in its Run directory. A manager turn is the one path that writes an instructions
file into a working directory: the backend writes it into the session cwd (CLAUDE.md for Claude Code, AGENTS.md
for the other backends). Codex reads at most `project_doc_max_bytes` of project AGENTS.md text (32 KiB by default)
and cuts the rest, so every Codex launch passes `-c project_doc_max_bytes=1048576` (`PROJECT_DOC_MAX_BYTES`,
`rust/crates/backends/all/src/drivers/codex/project_doc.rs`), and a manager text over that budget fails the launch.

---

## 11. Implementation Status

### 11.1 Completed (MVP)

**Backend**
- Rust server (`rust/crates/app/server/src/main.rs`)
- All API routes: `/api/sessions`, `/api/chat`, `/api/internal/delegate` (full list: the route tables in `rust/crates/app/server/src/routes` and the packages in `rust/crates/app/server/src/packages/mod.rs`)
- Master Agent as Claude Code session (`rust/crates/runtime/tasks/src/master_run.rs`) with `--resume` support for persistent conversations. Supports any configured backend via the pluggable `AgentBackend` trait (`rust/crates/runtime/services/src/hooks.rs`)
- Delegation CLI (`rust/crates/app/cli/src/commands/delegate.rs`) — called by the master to spawn workers via `POST /api/internal/delegate`
- Worker spawner (`rust/crates/runtime/tasks/src/execution.rs`, `rust/crates/runtime/tasks/src/spawner_prompt.rs`, `rust/crates/runtime/tasks/src/spawner_backends.rs`) — creates isolated git worktrees, builds enriched prompts, spawns workers, and orchestrates the two-phase worker+reviewer pipeline
- Automatic review: on worker success, a Review Agent prefers a selectable backend outside the work and earlier work-run backends (configurable via `backends.calls.review`). It falls back to the writer and then another previously used backend when needed; failed reviewers stay excluded.
- Master trigger on completion: combined worker+reviewer summary is sent to the master agent via `trigger_master()` for user notification and follow-up decisions
- Session blocks (`rust/crates/runtime/store/src/session_events.rs` and the other `session_*.rs` blocks), `PlanRegistryManager` (`rust/crates/features/artifacts/src/plans.rs`), `TriggerManager` (`rust/crates/runtime/triggers/src/triggers.rs`), `StreamingManager` (`rust/crates/runtime/store/src/streaming.rs`)
- `init_charliebot_home()` (`rust/crates/app/server/src/home_init.rs`) — seeds `$CHARLIEBOT_HOME/` on first run with default `config.yaml`
- Memory store: `ensure_store` (`rust/crates/features/memory/src/memory.rs`) creates the scaffold (git repo + topics vocabulary) at first use, so a fresh home has no `memory/` directory until then
- Memory updates: sessions stage candidates via `charliebot memory add` (writes `staging/`, never `entries/`); the daily memory curator builds a user-approved diff that admits, revises, or evicts entries

**WebSocket Endpoints**
- `/ws/sessions/{session_id}` — session-level events (worker completion summaries pushed to chat)
- `/ws/terminal` — the profile's tmux-backed web terminal

Voice input records locally and ends one of two ways. With a live transcription backend the
browser also streams every audio chunk to the preview relay `/ws/voice/{session_id}`; on stop
the relay archives the recording it already received (under `sessions/{id}/voice/`, 16 kHz mono
PCM16 WAV plus a `.txt` with the final text) and pushes the final, and the browser uploads
nothing. The fallback — no final inside the budget or a relay failure — uploads the whole
recording: `POST /api/voice/{session_id}` persists it under `sessions/{id}/voice/`, then transcribes
it through the selected online backend and returns the text. A failed transcription keeps the
recording for the browser's retry.

**Frontend**
- Vanilla-JS UI under `web/static/js/`, served by the Rust server's static mounts (`rust/crates/infra/compat/src/static_files.rs`; Node.js/npm is build-time only: Tailwind CSS)
- Panels: the sessions sidebar plus the tab strip — Terminal, Plans, Chat
- The session WebSocket (`web/static/js/websocket.js`) drives the chat: rendering is fully driven by aggregated `message`/`stream` deltas, so a worker completion summary arrives as an assistant message
- Polls: the sidebar status poll adapts (3 s with running tasks, 10 s idle); an open session view polls its usage every 3 s while the master is thinking, and an open worker transcript polls every 2 s (all ride the page-timers registry, so a hidden tab polls nothing)
- Draft persistence: unsent message text is saved to localStorage per session (debounced 300ms) and restored on session switch-back or page reload

**Configuration**
- `$CHARLIEBOT_HOME/config.yaml` holds structure in sections (`server`, `paths`, `backends`, `accounts`, `voice`, `code_server`, `ui`, `slack`, `discord`, `feishu`, `publish`, `telegram`); `$CHARLIEBOT_HOME/credentials.yaml` holds every secret as section → key and is the single source of truth for API keys — no environment variables
- `backends.options`: configurable list of LLM backends (see that file for the current list); an option id names the model family, never a version, and starts with a prefix its type's usage source registers (the id rule: usage's startup check, `rust/crates/features/usage/src/backend_ids.rs`, refuses an id outside those prefixes). `context_window` (optional on a `cc-claude` option, required on `cc-anthropic-compatible`; an integer of at least 100000) replaces the declared 433000 auto-compact window for the option's own runs, its compaction calls and its usage panel ceiling (`drivers/claude_code/README.md`); `enable_review_image_reads: false` (optional, default `true`; on the `cc-anthropic-compatible` and `cc-openai-compatible` types) makes the entry's review runs deny `Read` of image and PDF files, for an endpoint that rejects image content blocks; `visible: false` (optional, default `true`) keeps the entry, and the same field on a `backends.pools` entry the pool, out of the web pickers (`picker_entries`/`picker_visible` in `rust/crates/infra/core/src/config.rs`); a hidden entry keeps its label wherever a label renders and still serves as a pool member, a `backends.calls` target and a switch target, and a session running it stays shown on it in the header menu
- `backends.pools`: named pools, each `{id, label, rule, members}`. Every member is a `backends.options` id under either rule. `rule: rotate` takes the next selectable member in rotation (a repeated id takes a larger share). `rule: priority` takes the best selectable subscription slot (the healthy tier first, then the login with the best weekly score), and pay-as-you-go members in declared order only when no subscription slot is selectable or the best subscription tier is overflow; each member's option names `billing: subscription|payg` on its `backends.options` entry; startup refuses a priority member whose option has no billing. Server startup refuses a pool member that is not an option id, and a cron step backend that names neither an option id nor a pool id (`backend_refs_check` in `rust/crates/features/cron/src/loader.rs`); the pool rules live in `rust/crates/runtime/agents/src/slot_selector.rs`
- A session whose backend is a pool id runs each turn on one member, which turn start records in the `pool_member` metadata slot (`rust/crates/runtime/agents/src/model_pool.rs`). Each member expands into slots, one per login of its provider or the option alone; a `cc-claude` option expands to the one login its `account` names, so a pool of single-login options chooses between Claude logins. The flat slot selector (`rust/crates/runtime/agents/src/slot_selector.rs`) picks among the slots. A priority pool takes subscription slots first: the healthy tier, then near full, then overflow. Within the best tier the logins of every option rank together by weekly score, and logins whose weekly scores differ by 0.02 or less tie: the most weight wins, then the least recently read login, then config order. Pay-as-you-go slots follow in declared order, and take the run only when no subscription slot is selectable or the best subscription tier is overflow. A rotate pool walks its members from a position kept in process memory; a restart or a new CLI process starts each rotate pool at its first member. A member that spends its quota during a manager turn is recorded out in `state/quota_ledger.json` until its stated reset, or for 30 minutes when the error states none. The turn continues as a retry run on the next member under a switch note naming the session chat log, its archives and the failed run's directory (`rust/crates/runtime/tasks/src/handoff.rs`); with no member left the turn ends with one error that lists each member. Removing a pool from `backends.pools` makes its id an invalid session backend and fails that session's next turn by name.
