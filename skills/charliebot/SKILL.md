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
4. `charliebot land --help` holds the landing contract: flags, the CI gate, records and exit codes. Beyond it:
   - `waiting` (exit 8) means the queued command owns the rest of the landing and wakes the session with its result.
   - A `landing-error` whose `pushed_at` is set names a commit main already holds.
   - When an `error` names main's pending runs, land again once they finish.
5. On landing, the master agent gets the summary.

### Merge-back failover

`charliebot land` binds to the calling run's session (`CHARLIEBOT_SESSION_ID`) and refuses a `--task` that names another session. A blocked landing (a moved base, failed or unstarted checks, a rebase conflict with no fix round left) keeps the work branch, PR, and worktree. A manager recovers it by a new implement delegation that carries the kept commits onto the current base. A rebase conflict within the limit is a fix round of its own task: the landing names the conflicting paths in `error`, and the task's review run resolves them; the resolved head gets a new independent review, which lands it, with no new delegation. Never hand-push.

A landing refuses before any push when a changed file holds a hardcoded backend choice; the refusal names each `file:line`. The call takes its backend from `backends.calls.<class>` through `charliebot backend resolve`.

When the CI gate applies, delivery blocks a base-branch commit without a `landing.json` record in state `landed`. A record in state `landed` delivers by the commit it names, once that commit is on the base.

Keep the runtime checkout (the clone the server runs from) at its current commit. A release-run server reads its page templates, page packages, static assets, prompt documents, skills and cron prompt files from the release directory beside its binary, so a checkout does not change them until the next switch; a server without a release reads them from the checkout. The `charliebot` CLI that agents run is the one in the directory the server was launched from. Only a release switch or the rollback in README.md (Quick start) moves the checkout. The server reloads prompt documents on each master run (`read_source_file` in `rust/crates/runtime/tasks/src/prompts/sources.rs`); static assets under `web/static` load on the next page load.

Base each new delegation on `origin/<branch>`, because the local branch can lag origin. To read another revision, use `git show <rev>:<path>` or a worktree of your own. Before relying on local ancestry to verify a landed commit, check whether the clone is shallow.

`skills/skill-management/SKILL.md` holds the rules for skill content, including when a finding may enter a skill.

### Codex transcript-recording errors

A long Codex-backed run can end with `failed to record rollout items` after its push. Verify the final state before treating the run as failed: the landed commit on `origin/<base_branch>` and the pushed branch on `origin`. When both hold, the work is done; a truncated chat summary is harmless. If the commit is missing, follow the usual stranded-commit recovery: cherry-pick it from the local task branch.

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

### Task-spec amendments

- `charliebot delegate` stores each task spec as JSON in `<child-session>/data/runs/<run>/task_spec.md`. The `goal` field holds the Markdown task text that the worker receives in its launch prompt.
- `<run>/task_spec.md` is the pinned copy of the spec that the run started with. Do not edit it: the expected-outputs gate reads this file, while later work and review runs read the spec from the task record in `metadata.json`, so an edit makes them disagree. Send a clarification with `charliebot session send`, or delegate again when the scope or `Expected Outputs` changes.
- A finished run stores its log as `agent.raw.ndjson.zst`; its decompressed content is unchanged.
- Later work and review runs read the spec from the worker session's task record in `metadata.json`.
- A worker that pauses on its own trigger sends its parent no notice. `charliebot session pending-triggers --session <id>` lists its pending triggers. The session detail and listing rows carry `pending_trigger_count` and `next_trigger_at`.
- A `charliebot session send` message stays pending until the current run ends, and can start one extra work run after review. A `--no-wake` message starts no run.
- The backend that `delegate` resolves runs every work run of the worker session, including follow-up runs. See `charliebot delegate --help`, Backend selection.

### Releases

- Each release is one commit on main. `scripts/release.sh` installs the server and CLI binaries that CI built for that commit when their sha256 checks pass. It refuses a commit unless every check in `dev/required-checks.txt`, `release-only` lines included, has a successful run on it and no run of it failed, and it waits for a required check that is still running. `charliebot land` waits for the unmarked lines alone, before queueing. It keeps the newest installs and the live release. It runs no trial or rehearsal: the checks live on the switch.
- The manager session responsible for a release runs `scripts/release.sh` and `scripts/switch-server.sh`.
- A change is live when the live release's commit contains it, for server code and for files in the runtime checkout. Use `scripts/switch-server.sh rust <commit>` to switch the live Rust release; the script owns its preflight and checks.
- After the release switch, compare each live screenshot that `scripts/switch-server.sh` prints for a commit with the demo before you report the change delivered. When the switch exits 7 with `not-visible` on a commit whose change only opens through interaction or only for a session the live server does not know, confirm that change from the screenshots its landing named, and name those screenshots and the check's reason in the delivery report; a `broken` verdict or failed check requires a fix instead. When the switch exits 8 (`SWITCH COMPLETE, LIVE JUDGE PENDING`), its switch ran under a run that has ended, so the live server refused that run's token and the judge waits; run the pending command the log names (`bash -c "$(cat <stage dir>/pending-judge.txt)"`) from a live run, then make the same comparison on its verdicts.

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
- Worker log display: the main chat panel shows only "worker {id} started/ended" with a general purpose description. Full logs belong in the worker panel only.
- Draft preservation: a user's unsubmitted message text is preserved per session when the user switches sessions.
- Process-session recovery:
  - Start each CLI run in its own process session so it survives a server restart.
  - On the next boot, reattach live runs and drain dead runs. Set a drained run's `ended_at` to its raw log's last write.
  - A reattached or drained run ends the way its first launch would end.
  - Exclude backends registered with `restart_reattach=False` and improve-loop controllers from restart reattachment.
  - Before a host reboot, record the live runs. After the boot, report the interrupted runs and check which of them to resume.
- For CLC run end conditions, resuming an errored session, context reset, landing a CLC change, or running its reviewer, read the charlie-code `README.md`.

### Long-running remote commands and triggers

`charliebot session trigger --help` states the flags, the limits and the cancel semantics. What it does not say:

- `--watch` specs: `PID`, `HOST:PID`, `slurm:JOBID`, `HOST:slurm:JOBID`, and `login:NAME`, a `host_auth.browser_logins` row that fires when the login reads ok. Registration runs the row's live readback and refuses a row that does not need the user, an unknown name, and a row this session already waits on. Kinds mix in one trigger, which fires when all targets finish.
- A local `--cmd` starts in the session cgroup and outlives the run that registered it; a `--host` command runs on that host instead. Registration prints one JSON object with `trigger_id`, `fire_at`, and the launch record. A rejected registration exits 2 and starts nothing; an SSH start failure exits 3.
- Wake reasons (the wake message begins `[Scheduled trigger fired | <reason>]`): `completed` (all targets finished and every `--cmd` exited 0; a SLURM job's result is in the suffix, so `FAILED 2:0` is a failed job), `watch failed` (the watch itself did not succeed), `timeout` (`--max-wait` elapsed, or a watch past four hours found a target unreachable).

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

The declared window is 433000 (compaction point 400000) for every run kind. An option that sets `context_window` (an integer of at least 100000; `cc-claude` and `cc-anthropic-compatible`) replaces it for that option's own runs; an option without the key keeps the declared window and a host export of `CLAUDE_CODE_AUTO_COMPACT_WINDOW`. `CLAUDE_CODE_AUTO_COMPACT_WINDOW` only lowers the auto-compact point, through `Math.min(model window, set value)`. Compaction triggers at window − min(max_output, 20k) − 13k, with an early warmup at 0.8×; an overrun compacts silently rather than erroring. The env owner is `headless_claude_env(run_kind, context_window)` in `rust/crates/backends/all/src/drivers/claude_code/claude_launch.rs`; the key's parser and its reading limits are described in `rust/crates/backends/all/src/drivers/claude_code/README.md`. Cold-cache compaction (`claude_compaction.rs`) runs `/compact` on the model `backends.calls.compaction` selects, only for the families `accounts.claude_compaction.families` lists; success is a new `compact_boundary` row whose served models all match that family.

## OpenCode Backend

- For DeepSeek models on OpenCode Go, set the workspace Privacy region to Global.
- When every request in an OpenCode session times out, check first whether the host has exhausted `fs.inotify.max_user_instances`. `@parcel/watcher` blocks the main thread permanently when it cannot obtain an instance.

---

## Claude Account Pool

Each `cc-claude` option runs on the one login its `account` names; a pool of options chooses between logins. Placement rules and limits live in `rust/crates/runtime/agents/src/slot_selector.rs` and `slot_scoring.rs`; mid-run stops live in `claude_relay.rs`.

- Config: `accounts.claude` in `$CHARLIEBOT_HOME/config.yaml` lists `label` and `config_dir` pairs, each directory one `CLAUDE_CONFIG_DIR` login. The config check names each mismatch with an option's `account`.
- A run never moves to another login. When its login runs out or is lost, the run ends and the pool moves the work to the next eligible member; at the warning line the run finishes where it is.
- A pool session keeps its member while that member stays selectable, and a priority pool also moves it from pay-as-you-go to subscription or from a near-full member to a healthy one. `ENABLE_HERD_RESERVATION=0` turns off the headroom that live and launching runs reserve.
- A reopened worker resumes its conversation only while the transcript and `prompt_snapshot.json` are on this host; otherwise it starts fresh from the chat and says so.
- Login loss: the usage panel shows `re-login needed: <config_dir>`. Log in on the host with `CLAUDE_CONFIG_DIR=<config_dir> claude login`.
- Which login ran: session metadata `claude_account`; `slot_switch` events give each change and the logins skipped.
- Headless: pass the expanded command body to `claude -p`; a bare `/command` can reach the model literally. `--resume` reports session-cumulative `modelUsage`.

---

## Usage Accounting

Panel math, run records and transcript forensics live in `usage-accounting.md` in this directory. In the same change that adds or renames a backend, update usage accounting: resolve historical backend ids from session records and config, and when a record moves or cleanup deletes it, the tally cache removes its usage from the page.

---

## Backend Choice

- For a closed-set backend choice, request `response_format: json_schema` and put a short `why` field before the enum. Give each candidate a one-line condition for when to choose it.
- Match a request that names a model by deterministic model-name matching.
- When Codex rejects a newly released model, run `codex update`; the CLI version determines model availability.
- A verify run's latency varies by backend. Name the backend when a plan cites a verification duration.

## Sidebar & Frontend

- The web terminal keeps tmux mouse mode on: tmux-side selection preserves logical lines across soft wraps, and browser-native selection under tmux breaks them at screen width.

- Register a new sidebar filter once in `web/static/js/sidebar/filters.js`. The filter pills, switching URLs, and URL restoration all derive from that registry.
- Before you use a utility class in `web/static/js/**` or a template, check its exact name against the committed `web/static/css/tailwind.css`. `text-emerald-400` and `text-emerald-400/50` are different selectors. Tailwind's content scan reads comments too, so never write an unused class name, even in a comment.

---

## Repo-to-Host Content Split

- The ownership cut comes first. A repository whose only user is the instance's user keeps its agent machinery in that repository. A repository with other users keeps none there: the machinery lives in the profile home (`$CHARLIEBOT_HOME`), and host files point into the repository.
- The agent machinery of a repository is everything that equips an agent to work on it: procedures and scripts (improve kits, round scripts, landing rules); the hosts where agents build and test, and the notices about those hosts' resources; CharlieBot configuration keys and profile paths.
- The instance's own rules name the repositories whose only user is the instance's user. A repository the instance's own rules do not name has other users. Read the instance's own rules before placing agent machinery in a repository.
- Before publishing host content to a repository with other users, scan it for personal absolute paths and usernames, internal infrastructure names, and session-derived material that identifies a real person.
- In a repository whose only user is the user, the repo-to-host invariant cuts by evolution. Evolving bodies stay in the repo behind pointers, while non-evolving entry skeletons (name, cron, timezone, prompt_file) may be seeded once into host files.
- Each server start seeds a default cron entry whose host file is missing and leaves every existing host file unchanged.
- Each host that has a backend for a new session runs one default manager, `CharlieBot Manager`, in the `CharlieBot` group; its id is fixed, so every start finds the same session, and an archived manager stays archived and receives no task. A task is built-in when its name is listed in `configs/cron.default.yaml`, its handler is registered, or all its prompt files are shipped under `prompts/cron/`. An unbound built-in task auto-binds to the open manager on startup, tick and run-now; the manager's instructions come live from `prompts/cron/charliebot_manager.md`.

---

## Diff Comment Batches

A message beginning `[Diff comments · <repo> · <base>..<head> @ <sha>]` is a batch of line-anchored review comments on that diff. Numbered entries cite `file:line` on the stated side at the stated head SHA, and `[suggestion]` entries contain literal replacement code.

Treat the head branch as the working branch and turn the batch into one delegation by default; `quick-edit` fits when suggestions dominate. After the changes land, respond to every numbered item as done, deviated with a reason, or a question back, and direct the user to refresh the same `/diff` link to review again.

## SLURM Submit + Watch

Submit with `sbatch --parsable` (it prints only the job id), then watch it. Prefer the remote form: submit over ssh on a cluster login host and watch with `HOST:slurm:JOBID`; the trigger server needs no slurm installed for it, because `sacct` runs on the cluster over ssh. Local specs use `slurm:JOBID`.

- Give every `sbatch` command absolute output and error paths, with the home prefix expanded.
- Filter credentials from printed environments, and keep job-log directories at mode `700`.
- If a batch script calls `srun`, submit `sbatch --wrap "bash script.sh"`; if it runs programs directly, submit `sbatch --wrap "srun bash script.sh"` so the outer `srun` binds the GPUs.
- `sacct` formats times in the local time zone of the process that runs it; check that zone before aligning `sacct` times with other logs.
- The watcher handles whole non-array allocations only: watching an array job by its base id fails, because `sacct -X` reports the allocation and the array tasks stay invisible to it.
- verify-on-create rejects a trigger whose ssh probe fails; the probe runs with `BatchMode=yes`. When the probe fails because a user-only action remains, end the run with a blocker report per `prompts/task_base.md`, and register the trigger after the probe succeeds.
- Keep `--message` a short label (capped at `MAX_TRIGGER_MESSAGE_CHARS`); the wake lands back in the same session with its full history, so the label only names which watch fired.

---

## Cron Tasks

One job per file, `$CHARLIEBOT_HOME/config.d/cron.d/<name>.yaml`, hot-reloaded. A broken file fails that job alone. Read the directory again before you edit it, since other sessions change it.

- Manage tasks with your run token through `/api/cron/tasks` (`POST`, `PUT /{name}`, `DELETE /{name}`, `POST /{name}/run`). `handler`, `steps` and `improve_host` are edited in the file. The access key is the user's credential. An error answer names its reason.
- A new task first fires on its next occurrence after one full tick. `timezone` defaults to the instance zone; pin it for a local-time task.
- A fire is skipped while earlier work of the task runs, while the host awaits login approval, or while the bound session is archived; the record gives the reason. Before each fire the server runs `charliebot backend check` over the profile's prompts, skills, scripts, improve kit, memory entries and the task's prompt files; a hit fails the fire and posts each `file:line` to the bound session, and at server start the same sites go to each enabled task's bound session.
- `mode: master` sends the prompt to the bound session. Any other `prompt_file` task sends its name, and the session decides whether and when to run it with `charliebot delegate --bound-task <name>`. `steps` run in order, each after the previous exits 0, and report once. `handler` posts its result.
- The bound session's backend runs the task. Set it with `POST /api/sessions/{id}/backend`.
- `charliebot session cancel <worker id> --reason <text>` stops a worker, its triggers and its local processes; the answer lists what it could not stop, and processes on a remote host are not covered.
- Slack auto-reply: `handler: slack_auto_reply`, `cron: "* * * * *"`, a bound `session_id`, no `mode`. `enabled` is its master switch. Turn the feature on by setting `enabled: true` in the task file the host keeps, after the operator has approved it. `slack.auto_send_places` in `config.yaml` (default `[public_channel]`) names the places it may post in.

## Improve Loop Control

`charliebot improve stop` marks the session's running improve loop stopped; the session comes from `CHARLIEBOT_SESSION_ID`. A successful stop prints `stopped` and exits 0. With no running loop, the command prints a message and exits 1. The current iteration finishes, and the next `charliebot improve start` in the same session starts a new loop.

---

## One-shot backend calls

A one-shot call dispatches to the per-backend `one_shot_text` overrides (claude, codex, opencode), which run tool-less; the claude override also disallows Read. A one-shot that needs file or tool access binds the base `AgentBackend.one_shot_text` explicitly for every backend; `rust/crates/features/explain/src/explain.rs` binds it through `agent_one_shot_text`.
