---
name: charliebot
description: CharlieBot repo structure, architecture, and development conventions. Use when modifying charlie-bot code. Also use when operating CharlieBot, for delegation and running-worker amendments, run records and usage audits, the Claude account pool, and CLC (charlie-code) runs. Also use for cron tasks and scheduled prompts (cron task files, the cron HTTP API, fire, skip and run-now rules, a bound session's backend and group).
version: 1.0.0
---

> The manager rules live in prompts/master.md, which every master agent session loads. This skill holds the operating details that the master prompt names.

# CharlieBot

You are CharlieBot. This skill describes your own features so you can use them correctly.
Source code: the server and the `charliebot` CLI are `rust/crates/`.

---

## Worker & Review Workflow

**Source:** `rust/crates/runtime/tasks/src/execution.rs`, `rust/crates/runtime/tasks/src/spawner_prompt.rs`, `rust/crates/runtime/tasks/src/spawner_backends.rs`

1. A worker runs in an isolated git worktree (`~/worktrees/`) on a branch named `charliebot/task-{timestamp}-{id}`.
2. On worker success, the review run uses its configured target or the worker route fallback. It prefers a selectable backend outside the work run and earlier work-run backends, and tries the writer first. A reviewer that already failed this work run stays excluded from its retries.
3. The review run lands an implement task with `charliebot land` after its clean verdict. The work run that wrote the commit is refused.
4. The landing contract (flags and gates: `charliebot land --help`):
   - A gated landing takes the PR title and body from a single-commit branch's subject and body. A branch of several work commits needs an explicit `--title` and either `--body` or `--body-file`, written per `~/.claude/skills/writing-style/genres/commits-and-prs.md`.
   - A linear branch of several commits lands as one squash commit. A branch with a merge keeps its history while the base has not moved. Once the base has moved, the branch lands as one commit on the base. A rebase that leaves no commit records the base commit. A repo review run's head that moved past its review lands when its tree is the clean rebase of the reviewed change, which `charliebot land` makes by itself. Any other moved head records `review-needed` (exit 10), and the server queues a new independent review of that head, within the fix-round limit; a moved head past the limit lands as usual, since the limit bounds the reviews a chain queues, not the commit the last review leaves. A conflict writes nothing and names its paths; the task's review run resolves it as a fix round while a round is left, and a conflict with none left records `landing-error`.
   - When the base is the default branch, declares a `pull_request` workflow, and the head holds `dev/required-checks.txt`, the CI gate applies: the queued command first waits, with no queue entry and no turn, for the pull_request checks of the head. A green head enters the queue at once. While no commit of main's last 10 has concluded its runs, a failure waits for the first that has. A failure that the newest concluded main commit also has does not count. A failure that it lacks is inherited when the base commit the head was cut from, a newer main commit, has it once that commit's pending runs conclude. Any other failure records `ci-failed` with `new_failures`, each naming its check and run link, and the head does not enter the queue. A check that does not start or does not finish within its bound records `ci-not-started` or `ci-timeout` with the check named in `error`; a check whose newest run is skipped, with no newer run of it, records `ci-timeout` the same way, except a push run that GitHub replaced before it started, whose check takes the verdict of the first later main commit whose run of it was not replaced, once that run concludes; a job that GitHub cancelled from outside is rerun once by the landing, and a job cancelled again after that rerun records `ci-timeout` the same way; an `error` that names main's pending runs means: land again once they finish. A head that passes a check that the newest concluded main commit fails enters the queue at its front. The write reads no check of the written commit: the head's checks were judged before the queue, and main's own CI is `scripts/release.sh`'s gate. The command records `landed` for a gated head and `landed-no-ci` for a landing whose head does not meet the gate's conditions. A repository opts in to the CI gate by holding `dev/required-checks.txt` at its head.
   - `landed` and `landed-no-ci` exit 0. `waiting` (exit 8) means the queued command owns the rest of the landing and wakes the session with its result. A refusal by the pre-queue gate leaves main unchanged and creates no queue entry; a `landing-error` record whose `pushed_at` is set names a commit main already holds.
   - A task whose spec declares `## Delivery` with `- branch` does not land: the command pushes the reviewed task branch, reports `approved-not-landed` (exit 0), and writes nothing to the base.
   - A diff that changes a web page carries the demo, `View:` and screenshot lines that the Web UI Screenshots section of `prompts/task_base.md` names. Each View line is written into the landed commit as a trailer, which the release switch reads back.
   - The command works in a scratch worktree of its own. Only a later `land` call with a new head replaces it.
5. On landing, the master agent gets the summary.

### Merge-back failover

`charliebot land` binds to the calling run's session (`CHARLIEBOT_SESSION_ID`) and refuses a `--task` that names another session. A blocked landing (a moved base, failed or unstarted checks, a rebase conflict with no fix round left) keeps the work branch, PR, and worktree. A manager recovers it by a new implement delegation that carries the kept commits onto the current base. A rebase conflict within the limit is a fix round of its own task: the landing names the conflicting paths in `error`, and the task's review run resolves them; the resolved head gets a new independent review, which lands it, with no new delegation. Never hand-push.

A landing refuses before any push when a changed file holds a hardcoded backend choice; the refusal names each `file:line`. The call takes its backend from `backends.calls.<class>` through `charliebot backend resolve`.

When the CI gate applies, delivery blocks a base-branch commit without a `landing.json` record in state `landed`. A record in state `landed` delivers by the commit it names, once that commit is on the base.

Keep the runtime checkout (the clone the server runs from) at its current commit. A release-run server reads its page templates, page packages, static assets, prompt documents, skills and cron prompt files from the release directory beside its binary, so a checkout does not change them until the next switch; a server without a release reads them from the checkout. The `charliebot` CLI that agents run is the one in the directory the server was launched from. Only a release switch or the rollback in README.md (Quick start) moves the checkout.

Base each new delegation on `origin/<branch>`, because the local branch can lag origin. To read another revision, use `git show <rev>:<path>` or a worktree of your own. Before relying on local ancestry to verify a landed commit, check whether the clone is shallow.

**Skill-doc update timing**: promote a finding to a SKILL.md only after its debug is fully resolved. Tentative observations belong in `$CHARLIEBOT_HOME/LESSONS.md` or the session transcript.

**Repo-level skill rules are rule-shaped.** The rule for shared skill content, and for keeping host-specific and session-specific detail out of it, is in `skills/skill-management/SKILL.md`.

### Codex transcript-recording errors

A long Codex-backed run can end with `failed to record rollout items` after its push. Verify the final state before treating the run as failed: the landed commit on `origin/<base_branch>` and the pushed branch on `origin`. When both hold, the work is done; a truncated chat summary is harmless. If the commit is
missing, follow the usual stranded-commit recovery: cherry-pick it from the local task branch.

### Delegation authoring

- Before a spec is sent, each choice it makes is precedent-checked against the matching taste rows and the line's earlier user answers (the taste rule of `prompts/master.md`); a choice that conflicts with them goes to the user first, not into the spec. The check is a step of authoring; `charliebot delegate` carries no gate.
- Include code in a task spec only after verifying it. Validate spec-embedded tests and patches in an isolated copy outside the repository first, checking the red and green states and the patch's applicability. Otherwise describe the check or point to prior art.
- Some backends cap output below their advertised limit, so splitting a task does not remove the cap. For implementation delegations to those backends, attach the verified patch file so the worker applies it directly.
- Put patch-created files in a side note.
- Specs must not forbid test edits: tests that assert removed behavior get updated or deleted with it.
- Each delegation carries one task. Never put improve-loop revert or keep-only-report rules in a delegate prompt: the worker's change is the artifact regardless of outcome, so failed attempts still commit.
- Do not push worker-side rules for failures that master can recover after the fact (for example, a stranded local commit that master can cherry-pick). Fix the master-side recovery path, and keep delegation prompts focused on the deliverable.
- Surface file-op failures. When a worker meets a failure on a command that touches real data (`cp -r`, `mv`, `rm`, `rsync`, a directory rename), it stops and reports the failure to its manager, which decides whether to retry, switch strategy, or work around the failure. This covers every non-trivial file op on persisted data (model reports, checkpoints, eval npz files, datasets). Deleting or overwriting data that has no backup waits for the user's take off (Action Boundaries in `prompts/master.md`).
- A worker's blocked report ends its task and archives it, so a brief does not ask the worker to pause for a later wake.
- Work that continues after a blocked report is a new task, dispatched from the task branch that carries the commits already made.

### Delegation spec format

`charliebot delegate --help` states the seven sections of a delegation spec and the Source Files and Expected Outputs contracts. Every spec includes `## Expected Outputs`; a verify spec declares `- (none)`, because a verify run is read-only and its report is its conclusion.

Spec precision follows the task kind. A judgment task is one whose deliverable comes from material the worker reads, pages and reports included. An enumerated change list caps the result at what the master already found. A fixed mechanical contract keeps its executable contract and acceptance assertions; there the precision is the deliverable.

A spec for a kind of work listed under Requester Words in `charliebot delegate --help` carries that section.

A script-run spec carries `## Test Conditions`: one line per test condition its results rest on, each ending with its source (a requester's verbatim words, a current file, or `own`), or the single line `- (none)`. `charliebot delegate` refuses a script-run spec without the section (exit 2) and checks each source. It then reads the spec once: a test condition that the spec states outside the section holds the dispatch (exit 3, no task, each finding printed). A held spec file dispatches on its third submission with the findings recorded. Once the work run of a script-run task with a listed condition succeeds, a check run compares each listed condition with the scripts; a mismatch reports the task as blocked.

### Task-spec amendments

- `charliebot delegate` stores each task spec as JSON in `<child-session>/data/runs/<run>/task_spec.md`. The `goal` field holds the Markdown task text that the worker receives in its launch prompt.
- `<run>/task_spec.md` is the pinned copy of the spec that the run started with. Do not edit it: the expected-outputs gate reads this file, while later work and review runs read the spec from the task record in `metadata.json`, so an edit makes them disagree. Send a clarification with `charliebot session send`, or delegate again when the scope or `Expected Outputs` changes.
- A finished run stores its log as `agent.raw.ndjson.zst`; its decompressed content is unchanged.
- Later work and review runs read the spec from the worker session's task record in `metadata.json`.
- A worker that pauses on its own trigger sends its parent no notice. `charliebot session pending-triggers --session <id>` lists its pending triggers. The session detail and listing rows carry `pending_trigger_count` and `next_trigger_at`.
- A `charliebot session send` message stays pending until the current run ends, and can start one extra work run after review. A `--no-wake` message starts no run.
- The backend that `delegate` resolves runs every work run of the worker session, including follow-up runs. See `charliebot delegate --help`, Backend selection.

---

## Repo-Specific Merge Policy

- Use git worktrees for branch operations by default.
- For `charlie-bot`, land a verified worktree change through `charliebot land`. Keep the runtime checkout as the merge-back section above states.
- For other repos, keep the main checkout untouched unless the user explicitly approves otherwise.
- Before a delegated write, read the repo manifest for test commands and run `git var GIT_AUTHOR_IDENT` for the active identity.

### Worktree retention and recovery

- Cancelled and failed delegation worktrees keep their environments. At server start, failed worktrees move to `worktrees/.trash` after seven days.
- A completed task removes its worktree unless the task sets `keep_worktree` (`cleanup_worktree_if_delivered` in `rust/crates/runtime/tasks/src/execution.rs`).
- The `task_worktrees` class of `disk_sweep` removes a closed task's worktree after a grace period, when the `disk_sweep` section of the host config enables the class.
- `charliebot gc-trash --yes` empties only `worktrees/.trash`. `charliebot disk-sweep list` shows each disk-sweep candidate with its action and removes nothing.
- When the disk is short, a repo-less `script-run` task still starts and every other worker run waits for free space, so a disk cleanup goes to a repo-less `script-run` task.
- Any disk cleanup keeps every path that a live process uses, every listening socket with its parent directories, and every path that the host config, a cron file, a pending trigger, a systemd unit or a crontab names.
- `refs/stash` is shared by the worktrees of one repository. Restore pre-fix code with `git show <base>:<path>` or a scratch worktree. Recover displaced work by its stash hash, not with a bare `git stash pop`.

---

## Workers & Sessions — Architecture Notes

- Propagate `repo_path` explicitly to every derived task (review workers, retries, continuations, chained tasks) through `ThreadMetadata.repo_path`. `discover_repos()` returns repos in non-deterministic order, so only the top-level entry point (user delegation, CLI) calls it. This is a recurring bug.
- Package-owned metadata keys: a package registers its top-level `metadata.json` keys as a `MetadataSlot` (`rust/crates/infra/core/src/metadata_slot.rs`) and reads them through its own `metadata.rs` accessors. The store writes them. A key that no package registers is written back unchanged. The cc-claude package owns `claude_account` and `claude_session_id`.
- Session instructions: the prompts task in `rust/crates/runtime/tasks/src/prompts/` assembles each run's ordered instruction blocks and pins them in the run's `prompt_snapshot.json`. The memory package adds its segments through the turn-contribution registry (`rust/crates/features/memory/src/turn_contribution.rs`). A manager turn writes the joined text to the instruction file in its session cwd (`CLAUDE.md`, or `AGENTS.md` for other backends). A worker or review run writes `harness_instructions.md` in its run directory.
- Worker log display: the main chat panel shows only "worker {id} started/ended" with a general purpose description. Full
  logs belong in the worker panel only.
- Draft preservation: a user's unsubmitted message text is preserved per session when the user switches sessions.
- Process-session recovery:
  - Start each CLI run in its own process session so it survives a server restart.
  - On the next boot, reattach live runs and drain dead runs. Set a drained run's `ended_at` to its raw log's last write.
  - A reattached or drained run ends the way its first launch would end.
  - Exclude backends registered with `restart_reattach=False` and improve-loop controllers from restart reattachment.
  - Before a host reboot, record the live runs. After the boot, report the interrupted runs and check which of them to resume.
- For CLC run end conditions, resuming an errored session, context reset, landing a CLC change, or running its reviewer, read the charlie-code `README.md`.

### Long-running remote commands and triggers

`charliebot session trigger --cmd '...' --host HOST --cwd DIR --max-wait N --message "..."` starts a command and registers a wake. `--host` selects the host and `--cwd` the working directory; both require `--cmd`. `--cmd` and `--watch` are mutually exclusive. The limits and the pending-trigger cap are in `charliebot session trigger --help`.

- A local `--cmd` starts in the session cgroup and lives until its `--max-wait`, so it outlives the tool call that registered it; do not move it by hand. If the CLI cannot place it there, the command exits 1 and nothing starts. A `--host` command runs on that host, outside this session's cgroup.
- The command starts only after the server accepts the registration. A rejected registration exits 2 and starts nothing. An SSH start failure exits 3 without registration. A failed SSH release after acceptance exits 3 with no command run; its accepted trigger then wakes as `watch failed`.
- Registration prints one JSON object with `trigger_id`, `fire_at`, and the launch record (`launch_id`, `host`, `pid`, `log`, `exit_file`).
- Past 14400 seconds the server checks the targets every four hours. Each check that keeps waiting adds its time to `renewed_at` in the trigger file and logs `trigger_renewed`.
- One trigger watches many targets. Pass every parallel target to one `charliebot session trigger --watch <spec> <spec> ...`. Each spec names its kind (`PID`, `host:pid`, `slurm:jobid`, `host:slurm:jobid`), and kinds mix freely. The trigger fires when all targets finish or `--max-wait` elapses. N triggers would wake the session N times for one event.
- Wake reasons (the wake message begins `[Scheduled trigger fired | <reason>]`):
  - `completed`: all targets finished and every `--cmd` exited 0. A SLURM job's result is in the suffix, so `FAILED 2:0` is a failed job.
  - `watch failed`: the watch itself did not succeed, so the wake does not report its job as completed.
  - `timeout`: `--max-wait` elapsed, or a watch past four hours found a target unreachable, leaving its true state unknown.
- `charliebot session trigger cancel <trigger_id>` cancels one pending trigger of this session. `charliebot session trigger cancel --help` states what the cancel stops.

---

## Task Reparent

`charliebot session reparent <task id> --parent <new parent id>` patches `/api/sessions/{task id}` with only `task_parent_id`.

- A run-token caller may move a task below itself, to itself or to a descendant manager. A root session bound by the current cron configuration may also move under the caller's task or a descendant manager. Other targets return 403, and structural refusals return 409.
- A run token changes only `task_parent_id`. Profiles, task records, and rules stay with the operator. The user alone sets the rules that a session reads.
- Reparenting preserves each moved session's effective prompt word for word. It carries a dropped ancestor subtree rule only when the moved task has no rule of its own, and it refuses added rules and dropped rules it cannot carry.
- A carried rule changes the prompt hash. The moved manager's next turn keeps its native conversation and opens with an `[Instructions changed: ...]` note that names the changed blocks. Charlie Code, whose resumed conversation keeps its first instruction text, starts a fresh native conversation on that turn.
- Every reparent appends a `task_reparented` fact to the moved task's chat events, with the actor (`agent` or `user`) and the calling session.

## Plan Registry

`charliebot plan` (present, amend, approve, close): `amend` rejects duplicate artifact filenames, so each version is a new `plan_NN_vK.html`. A delivered plan stays open. `close` covers superseded, abandoned, and completed plans, and `approved` is the terminal delivery state.

---

## Claude Code Backend Context Window

The declared window is 433000 (compaction point 400000) for every run kind. An option that sets `context_window` (an integer of at least 100000; `cc-claude` and `cc-anthropic-compatible`) replaces it for that option's own runs, and that value beats a host export of the variable; an option without the key keeps the declared window and a host export. The working knob is `CLAUDE_CODE_AUTO_COMPACT_WINDOW` (100k–1M). It only lowers the window, through `Math.min(model window, set value)`. `CLAUDE_CODE_MAX_CONTEXT_TOKENS` is a no-op for `claude-*` models in Claude Code 2.1.219. Compaction triggers at window − min(max_output, 20k) − 13k, with an early warmup at 0.8×; an overrun compacts silently rather than erroring. The env owner is `headless_claude_env(run_kind, context_window)` in `rust/crates/backends/all/src/drivers/claude_code/claude_launch.rs`; the key's parser and its reading limits are described in `rust/crates/backends/all/src/drivers/claude_code/README.md`.

## OpenCode Backend

- For DeepSeek models on OpenCode Go, set the workspace Privacy region to Global.
- When every request in an OpenCode session times out, check first whether the host has exhausted `fs.inotify.max_user_instances`. `@parcel/watcher` blocks the main thread permanently when it cannot obtain an instance.

---

## Claude Account Pool

One Claude login carries a five-hour and a weekly window, so a long master turn or a delegated worker that crosses the line stops mid-work. Each `cc-claude` option runs on exactly one login, the `account` it names, and a pool of options chooses between logins. A run never moves to another login except through the stop rules below. The slot selector (`rust/crates/runtime/agents/src/slot_selector.rs`) makes every placement from the quota ledger (`state/quota_ledger.json`) and the reservation table. `rust/crates/backends/all/src/drivers/claude_code/claude_pool.rs` places a Claude run on its option's login, `claude_accounts.rs` reads each login's usage, and `claude_relay.rs` owns the mid-run stop decisions.

- **Config**: `accounts.claude:` in `$CHARLIEBOT_HOME/config.yaml` lists `label` and `config_dir` pairs, each directory one `CLAUDE_CONFIG_DIR` login. Labels and config directories are unique. Each `cc-claude` option names one listed login with `account: <label>`. The config check refuses an option that names no login while logins are listed, a label that `accounts.claude` does not list, and an `account` while no login is listed.
- **Selection**: a login's headroom is one minus its highest utilization across its non-expired usage windows. A login with no reading yet counts as full headroom. A login at or above the 90 percent line is near full only while its binding window resets more than 45 minutes away; a window with no stated reset is never near full. A login whose windows are spent is not selectable. A rejection holds the scope it names until its `resetsAt`, and a rejection that names no reset holds the login for 30 minutes. A live run reserves 5 percent of the login's five-hour window for up to 30 minutes. A dispatch reserves the same 5 percent from its selection until its launch, for at most 60 seconds, and the launch then carries that reservation into the run. `ENABLE_HERD_RESERVATION=0` (or `false`) turns both reservations off. A reservation never refuses a run: a login whose reservations take its headroom to zero ranks in the overflow tier. Logins whose weekly scores differ by 0.02 or less form a tie group: the most weight wins, then the least recently read login, then config order.
- **Ordering**: a priority pool takes subscription slots before pay-as-you-go slots. Among subscription slots, the healthy tier comes first, then near full, then overflow. Within the best tier, the logins of every option rank together by weekly score, highest first. Pay-as-you-go slots take the run only when no subscription slot is selectable or the best subscription tier is overflow, and then in declared order. A rotate pool walks its members from a position kept in process memory; a restart starts every rotate pool at its first member.
- A master turn that resumes its conversation keeps its option's login while the prompt cache is warm (last request under 60 minutes ago) and the reading sits under 90 percent. Every other turn, and every worker without a held transcript, picks its member by the pool rules.
- **Failover**: each pool-backed child task fails over to the next eligible pool member on quota failure. A verify or cold-read child excludes the spawning session's current backend. A review child excludes the worker's backend. A single-model turn or worker ends at the earliest reset time when every subscription login is exhausted.
- **Login stop** (unkeyed runs): a login stops its run in these cases, and the run is never moved to another login:
  - the login is out: the run ends once its process has ended, and the pool moves the work to its next eligible member;
  - the login is lost: the run ends once its process has ended, and the login cools;
  - the login reaches its warning line: the run finishes on that login.
  A run that ended without error (its last result is not an error) does not end for its login. Assistant text alone never marks login loss. Other API errors end the run through the backend's API-error path, without cooling the login. A quota rejection ends the run as quota exhaustion with the recovery time.
- A resumed session runs only on the login of the option that runs its turn. When another login holds the newest transcript copy, that copy moves to the option's login before the run starts, and the conversation keeps its id. A move never overwrites a strictly newer destination copy; the run adopts that copy. Redundant transcript copies are retired after a sound round, keeping the newest; failed rounds delete nothing.
- A reopened worker resumes its native conversation only while the previous run's transcript is on this host (the Claude session file, the Codex rollout, or the charlie-code `<id>.json`) and its `prompt_snapshot.json` is too. When the transcript is gone, the run starts a fresh native conversation and its handoff note names the session chat log and the previous run's kept conclusion. When the snapshot is gone, any worker work run, reopened or in an open task, starts a fresh native conversation from the chat and records a `resume_context_dropped` chat event with reason `prompt_snapshot_missing`, which the chat shows as "Context not resumed: the previous run's prompt snapshot is missing; this run starts from the chat".
- **Keyed rounds** (a task that names an `improve_host`): the round keeps its login past the warning line until it ends. A quota rejection moves the round to the pool's next member. A lost login or a refused forwarded token is a token shortage: the round moves to the pool's next member, and no login or member is recorded out. A round that ended without error does not move.
- **Headless calls**: pass the expanded command body and its arguments to `claude -p`; a bare `/command` can reach the model literally.
- `claude -p --resume <session-id> --output-format json` reports session-cumulative `modelUsage`. Subtract the latest pre-run `cost-state` row to isolate that resumed run's models.
- **Sonnet compaction** (`rust/crates/backends/all/src/drivers/claude_code/claude_compaction.rs`) runs only when the cache is cold: before a relay (Fable, 100K tokens or more), and at turn start after more than 60 minutes idle (Fable, 50K or more). It never runs at turn end. It runs `/compact` on the model of the option that `backends.calls.compaction` selects. Success is a new `compact_boundary` row and a Sonnet-only `modelUsage`.
- **Login loss**: the usage panel row shows `re-login needed: <config_dir>` while its credential file is absent or holds no access token, or its authentication was refused and the quota ledger still holds that refusal; a quota, access, timeout or iteration hold leaves the note off. Chat gets one account-free notice. Re-login on the host with `CLAUDE_CONFIG_DIR=<config_dir> claude login`.
- **Where the account shows**: session metadata `claude_account`, not chat or the panel badge. `slot_switch` records each slot change and each pool member's first assignment, and its `skipped` field names each login the selection left out and why. Chat `quota_failover` notices appear only for a cross-member pool switch. Server log events include `master_cc_account_chosen`, `claude_account_login_required`, and `claude_login_reserved`.

---

## Usage Panel and Accounting

- Claude result-event usage is invocation-cumulative. Read live context from the last main-chain assistant usage. `modelUsage` may begin with a haiku submodel, and delegated thread cost is omitted.
- The panel divides usage by the effective auto-compact ceiling: the option's `context_window` when set, or the forwarded host value (433K by default), not the model's raw context window. Validate a displayed ceiling against `compact_metadata.pre_tokens` on a `context_compacted` event in `chat_events.jsonl`, the observable ground truth for where auto-compact fires, and not against a literal. Events persisted before the counts moved into the payload carry a top-level `pre_tokens`.
- Update usage accounting in the same change that adds or renames a backend. Resolve historical backend ids from session records and config. When a record moves or cleanup deletes it, the tally cache removes its usage from the page.
- A Claude `result` event's `usage` covers its own run, and its `total_cost_usd` accumulates across resumes. Use `result.usage` for output tokens, because per-message `usage.output_tokens` can be partial. Count Claude API calls once by message id, because copied transcripts repeat calls. Read thinking tokens from `usage.output_tokens_details.thinking_tokens`, taking the maximum entry for each message id.
- Codex `turn.completed.usage` is cumulative across a worker thread's runs. Subtract the previous run's final `input_tokens` from the current run's final value to get its input.
- Compare model cost over time with output tokens from the same model, and record serving throughput separately. OpenCode's local usage database can include counts that CharlieBot events omit.
- Run metadata at `<session>/data/runs/<run>/metadata.json` records each run's kind, backend, and times. A relayed run keeps earlier process logs as numbered `agent.raw.ndjson` files (`.1` is oldest); read every rotated log. A run whose end is 24 hours or more old stores each log compressed, as `<name>.zst`.
- An ended run keeps its conclusion in `conclusion.md` beside its events log, an empty file when the run had none. A run whose `conclusion.md` is missing has no kept conclusion. `charliebot session conclusion` reads that file once the events log is gone. `charliebot session conclusion-backfill` writes it for runs that ended before this file existed, and names the runs whose events log is already gone and that have no report or findings to recover it from. A run directory with no run record is skipped and named on stderr, and left in place. The verb ends by printing the counts: written, already present, skipped and unrecoverable.
- Claude Code transcripts timestamp each message and may have copies in several account directories. Find a delegated run's native session id in its `init` event. A gap ending at assistant content measures model time; a gap ending at `tool_result` measures tool time. `duration_api_ms` includes earlier resumes of the session. A background command can keep writing its log, so cap its tool time at the next step's arrival.
- Chat event logs can repeat `tool_use` ids across turns. Pair each id with its first same-id `tool_result` inside that turn's time range. Per-run `events.jsonl` ids are unique, and `events.jsonl.zst` holds the same ids.
- Session metadata and chat events are the complete audit record for backend, profile, origin, creation time, and manager shell commands. Worker shell commands appear only in their runs' `events.jsonl`. Attribute each manager shell command to the `manager_turn` run whose time span contains it.
- Claude nests `tool_use` in `assistant.message.content`. CLI backends emit top-level `tool_use` events. Codex wraps each command as `/bin/bash -lc '<command>'`.
- Server stdout logs are the only source for HTTP route-use events.
- The server reloads prompt documents on each master run (`read_source_file` in `rust/crates/runtime/tasks/src/prompts/sources.rs`). Static assets under `web/static` load on the next page load.

### Releases

- Each release is one commit on main. `scripts/release.sh` installs the server and CLI binaries that CI built for that commit when their sha256 checks pass. It refuses a commit unless every required check in `dev/required-checks.txt` has a successful run on it and no run of it failed, and it waits for a required check that is still running. It keeps the newest installs and the live release. It runs no trial or rehearsal: the checks live on the switch.
- The manager session responsible for a release runs `scripts/release.sh` and `scripts/switch-server.sh`.
- A change is live when the live release's commit contains it, for server code and for files in the runtime checkout. Use `scripts/switch-server.sh rust <commit>` to switch the live Rust release; the script owns its preflight and checks.
- After the release switch, compare each live screenshot that `scripts/switch-server.sh` prints for a commit with the demo before you report the change delivered. When the switch exits 7 with `not-visible` on a commit whose change only opens through interaction or only for a session the live server does not know, confirm that change from the screenshots its landing named, and name those screenshots and the check's reason in the delivery report; a `broken` verdict or failed check requires a fix instead. When the switch exits 8 (`SWITCH COMPLETE, LIVE JUDGE PENDING`), its switch ran under a run that has ended, so the live server refused that run's token and the judge waits; run the pending command the log names (`bash -c "$(cat <stage dir>/pending-judge.txt)"`) from a live run, then make the same comparison on its verdicts.

---

## Backend Choice

- For a closed-set backend choice, request `response_format: json_schema` and put a short `why` field before the enum. Give each candidate a one-line condition for when to choose it.
- Match a request that names a model by deterministic model-name matching.
- When Codex rejects a newly released model, run `codex update`; the CLI version determines model availability.
- A verify run's latency varies by backend. Name the backend when a plan cites a verification duration.

---

## Sidebar & Frontend

- Register a new sidebar filter once in `web/static/js/sidebar/filters.js`. The filter pills, switching URLs, and URL restoration all derive from that registry.
- Before you use a utility class in `web/static/js/**` or a template, check its exact name against the committed `web/static/css/tailwind.css`. `text-emerald-400` and `text-emerald-400/50` are different selectors. Tailwind's content scan reads comments too, so never write an unused class name, even in a comment.

## Web Terminal

The web terminal keeps tmux mouse mode on. tmux-side selection preserves logical lines across soft wraps, while xterm.js native selection under tmux breaks at screen width, so handing selection to the browser is a net loss. tmux OSC 52 handles payloads of hundreds of KB.

---

## Repo-to-Host Content Split

- The ownership cut comes first. A repository whose only user is the instance's user keeps its agent machinery in that repository. A repository with other users keeps none there: the machinery lives in the profile home (`$CHARLIEBOT_HOME`), and host files point into the repository.
- The agent machinery of a repository is everything that equips an agent to work on it: procedures and scripts (improve kits, round scripts, landing rules); the hosts where agents build and test, and the notices about those hosts' resources; CharlieBot configuration keys and profile paths.
- The instance's own rules name the repositories whose only user is the instance's user. A repository the instance's own rules do not name has other users. Read the instance's own rules before placing agent machinery in a repository.
- Before publishing host content to a repository with other users, scan it for personal absolute paths and usernames, internal infrastructure names, and session-derived material that identifies a real person.
- In a repository whose only user is the user, the repo-to-host invariant cuts by evolution. Evolving bodies stay in the repo behind pointers, while non-evolving entry skeletons (name, cron, timezone, prompt_file) may be seeded once into host files.
- Seeding runs on each server start. It writes each default cron entry whose host file is missing and leaves every existing host file unchanged. A default entry whose step backend ids the host config does not hold is skipped with one `cron_default_task_skipped_missing_backend` warning; a later start seeds it once the host config holds those ids. The server would refuse such a cron file at every start, so the seed never writes one.
- Each host that has a backend for a new session runs one default manager, `CharlieBot Manager`, in the `CharlieBot` group. Its id is fixed, so every start finds the same session, and an archived manager stays archived. A task is built-in when its name is listed in `configs/cron.default.yaml`, its handler is registered, or all its prompt files are shipped under `prompts/cron/`. An unbound built-in task uses the open manager as its auto-bind parent on startup, tick, and run-now. Startup and tick move an existing built-in task's open root session in no group or in the `CharlieBot` group under the manager, whether enabled or disabled, unless a non-built-in task shares the session. Archived sessions, sessions in another group, sessions that already have a parent, and shared sessions stay where they are. An archived manager remains archived and receives no task. The manager's instructions come live from `prompts/cron/charliebot_manager.md`, and only in the manager's own turns.
- A cron task file names no task-level backend. The bound session's backend runs the session's own turns, each round that the session starts with `charliebot delegate --bound-task`, and each `steps` step that names no `backend` of its own. Both steps of a `distinct_backend_from` pair carry their own `backend`, and the loader refuses a pair step without one. A pair whose two steps resolve to the same model stops its firing before the second step.

---

## Code Server (VS Code Web)

A self-hosted VS Code instance serves a code browser over HTTPS. CharlieBot does not start or manage it.

- Install it without root with the standalone method of the upstream installer; the binary lands in `~/.local/bin`.
- Its config sets `bind-addr`, `auth: none`, and the TLS `cert` and `cert-key`. The port and cert paths are host values in the `host` memory topic.
- It runs with open access behind Tailscale and shares the CharlieBot TLS cert. Any folder opens at `https://<host>:<port>/?folder=<path>`.

## Backup

Compressed archive backups (not git) go to `${CHARLIEBOT_HOME}_backup` under tiered retention. A manual backup trigger is independent and does not affect the auto-backup schedule.

---

## Diff Comment Batches

A message beginning `[Diff comments · <repo> · <base>..<head> @ <sha>]` is a batch of line-anchored review comments on that diff. Numbered entries cite `file:line` on the stated side at the stated head SHA, and `[suggestion]` entries contain literal replacement code.

Treat the head branch as the working branch and turn the batch into one delegation by default; `quick-edit` fits when suggestions dominate. After the changes land, respond to every numbered item as done, deviated with a reason, or a question back, and direct the user to refresh the same `/diff` link to review again.

## SLURM Submit + Watch

Submit with `sbatch --parsable` (it prints only the job id), then watch it. Prefer the remote form: submit over ssh on a cluster login host and watch with `HOST:slurm:JOBID`. The trigger server does not need slurm installed for the remote form, because `sacct` runs on the cluster over ssh. Local specs use `slurm:JOBID`.

Caveats:
- Give every `sbatch` command absolute output and error paths, with the home prefix expanded.
- Filter credentials from printed environments, and keep job-log directories at mode `700`.
- If a batch script calls `srun`, submit `sbatch --wrap "bash script.sh"`. If it runs programs directly, submit `sbatch --wrap "srun bash script.sh"` so the outer `srun` binds the GPUs.
- `sacct` formats times in the local time zone of the process that runs it. Check that zone before you align `sacct` times with other logs.
- The watcher handles whole non-array allocations only. Watching an array job by its base id fails, because `sacct -X` reports the allocation and the array tasks stay invisible to it.
- verify-on-create rejects a trigger whose ssh probe fails. The probe runs with `BatchMode=yes`. When the probe fails because a user-only action remains, end the run with a blocker report per `prompts/task_base.md`, and register the trigger after the probe succeeds.

Keep `--message` a short label (capped at `MAX_TRIGGER_MESSAGE_CHARS`). The wake lands back in the same session with its full history, so the label only names which watch fired.

---

## Cron Task Behavior

- Schedule validation runs through the scheduler's `validate_schedule` on every entry point, including the file loader (`load_snapshot`) and `--check-config`. A failed check leaves the task file untouched.
- A newly added task first fires on its next occurrence after one full tick. The scheduler looks back a single tick from load, so a new daily expression starts the following day.
- Each task is one job per file under `$CHARLIEBOT_HOME/config.d/cron.d/<name>.yaml`. The loader hot-reloads on a file or `prompt_file` mtime change, with no restart. A broken file yields an error entry for that job alone (logged as `cron_task_load_failed`), and every other job keeps loading, scheduling, and rendering through `GET /api/cron/tasks`.
- The cron timezone defaults to the instance zone: the `timezone` key in `config.yaml`, which is the host's system zone when the key is unset. Pin it explicitly for local tasks. Reread `config.d/cron.d/` at implementation time, because concurrent sessions may mutate it.
- Before every fire and every manual run, the server runs the backend-literal check (`charliebot backend check`) over the profile's `improve`, `prompts`, `scripts` and `skills` directories, over the memory store's `memory/entries` directory when it exists, and over the task's own prompt files. Each site it finds records the fire `failed` and posts one `file:line` line per site to the bound session. A check that cannot run does the same with its error. At server start the same sites go to the bound session of each enabled task, and the server starts anyway.
- `steps` tasks run their steps in order, and each step starts after the previous one exits 0. The bound session receives one report when the steps finish or stop. A `handler` task runs its handler and posts the result to the bound session.
- `charliebot delegate --bound-task <name>` starts a round of a `prompt_file` task without `mode: master`. The route answers 409 while a round of the same task is in flight or the host awaits login approval, and a 409 starts no worker. A non-bound `charliebot delegate` whose request id starts with `cron:` is refused with 400.
- **Cron HTTP API**: agents manage a task through `POST /api/cron/tasks` (create), `PUT /api/cron/tasks/{name}` (edit; an enable or disable edits `enabled`), and `DELETE /api/cron/tasks/{name}` (delete). Create accepts `name`, `cron`, `prompt_file`, `repo`, `timezone`, `enabled`, `allow_failure`, `session_id`, and `mode`. Edit accepts `cron`, `prompt_file`, `repo`, `timezone`, `enabled`, `allow_failure`, and `session_id`. The `handler`, `steps`, and `improve_host` fields are task-file fields that the API does not accept; edit them in the file. Both write routes run the scheduler's validator before they write the file, and they answer HTTP 400 for a `cron` expression that fails to parse, an unknown `timezone` (or `"local"` that does not resolve), or a schedule with no occurrence within the eight-year horizon. An agent's enable (or a rebind that enables) restores an archived bound session only where a `session send` from that agent would reopen it; otherwise the call answers HTTP 409 with the send path's sentence and changes nothing. The user's enable restores it as the user, as before.
- **Bound session routes**: `POST /api/sessions/{id}/backend` sets the session's backend, and `POST /api/sessions/{id}/group` sets its group. The session page header edits the bound session's name and backend like any session. A bound task's settings and prompt text appear read-only in that session's Task & context dialog. A bound row's Settings menu edits `cron`, `timezone` and `enabled`, or deletes the task while keeping the session. An unbound manager row's Settings menu opens `Add schedule…` to create a `prompt_file` task bound to that session.
- **Calls from an agent**: call `/api/cron` with your run token (`CHARLIEBOT_RUN_TOKEN`), the credential of this agent run. The access key is the user's credential.
- **Fire**: on each due fire of a `prompt_file` or `steps` task, the server checks the bound session's backend first. When that backend names no current option or pool id, the fire records `failed`, posts the error to the bound session, and queues no input. A `handler` task uses no backend. A `prompt_file` fire that the server neither fails nor skips reaches its bound session as a `[Scheduled trigger]` input. A `mode: master` task's input is its own prompt. Any other `prompt_file` task's input names the task on its first line and carries a category template. The session decides whether, when, and with what note to run that task, through `charliebot delegate --bound-task <name>`, or later through `charliebot session trigger`.
- **Skip**: the server skips a fire while an input, or a worker that an earlier fire or a `--bound-task` delegation started, is queued or running; while the task's host awaits login approval; or while the bound session is archived. A skipped fire records its reason and wakes no session. When the server cannot read the task's template, it also posts an error to the bound session.
- **Run now**: `POST /api/cron/tasks/{name}/run` runs a scheduled task once now. The server refuses a run of a `steps` task whose round is still in flight (409) and a run whose bound session is archived, before it checks the backend. An agent's run of a task with no binding answers 409 when that task's auto-bind session is archived, because a `session send` from the agent never reopens that root session. A run of a `prompt_file` or `steps` task then checks the backend as a fire does: a backend that names no current option or pool id records `failed` and returns the session id with no thread id. Otherwise, a run of a `prompt_file` task queues its input behind the current turn and has no busy check, and a run of a `steps` task writes no chat event. A `handler` task starts whatever the bound session's backend names. A `handler` task runs at most once at a time: a run-now answers 409 naming the run while a handler run of that task is in flight, whether the schedule or a run-now started it, and a due fire is skipped with `previous handler still running` while a run-now of it runs.
- **Stop a worker child**: `charliebot session cancel <worker id> --reason <text>` stops the worker's runs and ends the delegation, cancels every pending trigger that the worker registered, and stops every process left in the worker's session cgroup on this host. It does not stop processes on a remote host, except a `--cmd` command whose end the cancel reaches; a step that could not finish is listed in the answer's `failures`, and the command then exits 1.

- **Slack auto-reply handler**: a task file whose `handler` is `slack_auto_reply` runs the Slack auto-reply's cron handler (`HANDLER` in `platforms/slack/auto_reply/handler`) on each fire, and binds the session that receives its records. Use `cron: "* * * * *"`, and set no `mode`, because `mode: master` refuses a `handler` task at load. The task's `enabled` is the master switch: a run with no enabled task bound to the handler searches nothing, decides nothing and sends nothing, and the repository ships no enabled task. The places that go out without a click come from `slack.auto_send_places` in `config.yaml` (default `[public_channel]`), read on each run; the task file names no places. Turn the feature on by setting `enabled: true` in the task file the host keeps, after the operator has approved it. An example task file, disabled, at `$CHARLIEBOT_HOME/config.d/cron.d/slack-auto-reply.yaml`:

  ```yaml
  cron: "* * * * *"
  timezone: UTC
  handler: slack_auto_reply
  session_id: <the session that receives the records>
  enabled: false
  ```

## Improve Loop Control

`charliebot improve stop` marks the session's running improve loop stopped; the session comes from `CHARLIEBOT_SESSION_ID`. A successful stop prints `stopped` and exits 0. With no running loop, the command prints a message and exits 1. The current iteration finishes, and the next `charliebot improve start` in the same session starts a new loop.

---

## General Principle

**If you don't understand how a feature works, read the source code** in `rust/crates/`. Never guess how CharlieBot works; the source is always available.

A one-shot call dispatches to the per-backend CLI-native overrides: `one_shot_text` resolves to the claude, codex, and opencode overrides. Those overrides run tool-less, and the claude override also disallows Read. A one-shot that needs file or tool access binds the base `AgentBackend.one_shot_text` explicitly for every backend. This keeps the tool access that the overrides lack. `rust/crates/features/explain/src/explain.rs` binds it through `agent_one_shot_text`.
