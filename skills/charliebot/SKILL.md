---
name: charliebot
description: CharlieBot repo structure, architecture, and development conventions. Use when modifying charlie-bot code. Also use when operating CharlieBot, for delegation and running-worker amendments, run records and usage audits, the Claude account pool, CLC (charlie-code) runs, and the host configuration (config.star or config.yaml). Also use for cron tasks and scheduled prompts (cron task files, the cron HTTP API, fire, skip and run-now rules, a bound session's backend and group).
version: 1.0.0
---

> The manager rules live in prompts/master.md, which every master agent session loads. This skill holds the operating
> details that the master prompt names.

# CharlieBot

You are CharlieBot. This skill describes your own features so you can use them correctly.
Source code: the server and the `charliebot` CLI are `rust/crates/`.

---

## Worker & Review Workflow

- On worker success, the review run uses its configured target or the worker route fallback. It prefers a selectable
  backend outside the work run and earlier work-run backends, and tries the writer first. A reviewer that already failed
  this work run stays excluded from its retries. A review of a moved head, when the author and earlier rounds ran on one
  model, first takes a healthy subscription member on another model that reads images.
- A task lands directly only where the config's `github.direct_land_repos` allows it (absent: every repository).
  Elsewhere the reviewed task branch is published and the base stays unchanged; merge it by the repository's own route.
- `charliebot land --help` holds the landing contract. Beyond it:
  - `waiting` (exit 8): the queued command owns the rest of the landing and wakes the session with its result.
  - A `landing-error` whose `pushed_at` is set names a commit main already holds.
  - An `error` naming main's pending runs clears once they finish; land again then.
  - A rebase conflict opens a conflict round of the same task, at most two per chain and counted apart from the fix
    rounds: the review run resolves it and a new independent review lands the resolved head.
- A blocked landing keeps the work branch, PR and worktree; recover it with a new implement delegation that carries the
  kept commits onto the current base. Never hand-push.
- A landing refuses a changed file that holds a hardcoded backend choice; a call takes its backend from
  `backends.calls.<class>` through `charliebot backend resolve`.
- Where the CI gate applies, delivery blocks a base-branch commit without a `landing.json` record in state `landed`.
- Base each new delegation on `origin/<branch>`, because the local branch can lag origin. Before relying on local
  ancestry to verify a landed commit, check whether the clone is shallow.

### Releases

Each release is one commit on main; the manager session responsible for it runs `scripts/release.sh` and then
`scripts/switch-server.sh rust <commit>`, whose header comments hold their contracts. A change is live when the live
release's commit contains it. Only a release switch, forward or back to an earlier commit, moves the runtime
checkout, so keep it at its current commit.

To put each green version of main live without starting each switch by hand, hold the follower with
`charliebot session trigger --cwd "$CHARLIEBOT_REPO_ROOT" --max-wait 604800 --message "release follower" --cmd "scripts/release-follow.sh --min-gap 0"`.
It stops and wakes you with one sentence when something needs you; its header holds the contract. Stop it to pause;
to switch to one chosen commit, stop it and run the two scripts above.

A release-run server reads page templates, page packages, static assets, prompt documents, skills and cron prompt files
from the release directory beside its binary; a server without a release reads them from the checkout. Agents run the
`charliebot` CLI in the directory the server was launched from.

Before reporting SWITCH COMPLETE, the forward switch opens common pages at three window sizes. If a page fails
twice at the same size, the switch logs the page, size and reason and switches back. Pictures stay under
CHARLIEBOT_LOG_DIR/live-screenshots/<switch log name>/.

### Server-down message

`scripts/server-down-alert.sh` sends the operator a Slack direct message with the start command when the server has
stopped unexpectedly; it starts nothing. The operator turns it on and off with the crontab line in its header.

### Codex transcript-recording errors

A Codex-backed run that ends with `failed to record rollout items` succeeded when its commit is on
`origin/<base_branch>` and its branch is pushed. A missing commit is cherry-picked from the local task branch.

### Delegation

- Include code in a task spec only after verifying it (red, green, patch applies) in an isolated copy outside the
  repository; otherwise describe the check or point to prior art.
- Some backends cap output below their advertised limit, so splitting a task does not remove the cap. Attach the
  verified patch file for the worker to apply, and put patch-created files in a side note.
- Specs allow test edits: tests that assert removed behavior are updated or deleted with it.
- Each delegation carries one task and its deliverable. Improve-loop revert or keep-only-report rules stay out of it:
  failed attempts still commit. A failure the master can recover afterwards (such as a stranded local commit) is fixed
  on the master side, not by a worker rule.
- A worker whose command on persisted data (copy, move, delete, sync, rename) fails stops and reports to its manager.
  Deleting or overwriting data that has no backup waits for the user's take off (Action Boundaries in
  `prompts/master.md`).
- A worker's blocked report ends its task and archives it, so a brief does not ask the worker to pause for a later
  wake. Continuing work is a new task from the task branch that carries the commits.

### Delegation spec format

`charliebot delegate --help` states the spec sections and their contracts. Every spec includes `## Expected Outputs`; a
verify spec declares `- (none)`, because a verify run is read-only and its report is its conclusion.

Set `--needs-images` when the worker must look at a screenshot, a picture or a rendered page.

A judgment task (its deliverable comes from material the worker reads, pages and reports included) states goals: an
enumerated change list caps the result at what the master already found. A fixed mechanical contract keeps its
executable contract and acceptance assertions.

A spec that repairs a recorded fault names two to five of its recorded cases under `## Acceptance Tests`, each with the
place of its record (session and event, run, or log file) and what must be different now.

A task that gathers or interprets a request carries a `## Requester Words` section quoting the user before alignment,
and the aligned goal in `## Goal` once aligned (`prompts/master.md`).

A script-run spec carries `## Test Conditions`: one line per result condition with its source, or the single line `- (none)`. A cold read that finds a condition outside the section holds dispatch (exit 3). After a successful script-run with listed conditions, a check compares them with the scripts; the task completes, and a report that begins with `CONDITIONS: mismatch` names the rows that differ — read those rows before you use the results.

### Task-spec amendments

- `<run>/task_spec.md` is JSON (`goal` holds the task text), the pinned copy the run started with. The expected-outputs
  gate reads it, while later work and review runs read the spec from the worker session's `metadata.json`; so leave it
  unedited, and send a clarification with `charliebot session send`, or delegate again when the scope or
  `Expected Outputs` changes.
- A worker that pauses on its own trigger sends its parent no notice; `charliebot session pending-triggers --session
  <id>` lists its triggers.
- A `charliebot session send` message stays pending until the current run ends, and can start one extra work run after
  review. A `--no-wake` message starts no run.
- The backend that `delegate` resolves runs every work run of the worker session.

## Repo-Specific Merge Policy

- Branch work runs in git worktrees. `charlie-bot` lands through `charliebot land`; other repos keep the main checkout
  untouched unless the user explicitly approves otherwise.
- Before a delegated write, read the repo manifest for test commands and run `git var GIT_AUTHOR_IDENT` for the active
  identity.

### Worktree retention and recovery

- Cancelled and failed delegation worktrees keep their environments; at server start, failed ones move to
  `worktrees/.trash` after seven days. A completed task removes its worktree unless it sets `keep_worktree`. The
  `task_worktrees` class of `disk_sweep`, when the host config enables it, removes a closed task's worktree after a
  grace period.
- `charliebot gc-trash --yes` empties only `worktrees/.trash`; `charliebot disk-sweep list` removes nothing.
- The cron handler `session_files` (not a default task; config section `session_files`) moves the files that a session
  closed days ago keeps for itself to its own restic repository and removes each local file only after an equal
  comparison; `moved_files.md` in the session names what moved. `charliebot session-files list` is read-only;
  `charliebot session-files restore --session <id>` brings files back while the copy lasts. A run holds the sign of an
  apply disk sweep, so a release switch and a sweep wait for it. It takes no new session after 40 minutes, and the
  next run moves what its totals report as left.
- On a short disk only a repo-less `script-run` task still starts, so a disk cleanup goes to one.
- Any disk cleanup keeps every path that a live process uses, every listening socket with its parent directories, and
  every path that the host config, a cron file, a pending trigger, a systemd unit or a crontab names.
- `refs/stash` is shared by the worktrees of one repository: recover displaced work by its stash hash, not with a bare
  `git stash pop`.

---

## Workers & Sessions — Architecture Notes

- Propagate `repo_path` explicitly to every derived task (review, retry, continuation, chained) through
  `ThreadMetadata.repo_path`; only the top-level entry point calls `discover_repos()`, whose order is
  non-deterministic. This is a recurring bug.
- A package registers its `metadata.json` keys as a `MetadataSlot` (`rust/crates/infra/core/src/metadata_slot.rs`); the
  store writes them and keeps unregistered keys.
- Find a session by its name, goal or chat text with `charliebot session find <text>`.
- A closed session keeps `active` as its stored `status` in `metadata.json`. To tell whether a session is open, run
  `charliebot web status show --session <id>` for a manager (a closed one's first line starts with `Archived`); for a
  worker, which that command refuses, read `archived` in its row of
  `charliebot session tree --root <task_parent_id> --include-archived`.
- A manager turn's instructions are written to `CLAUDE.md` or `AGENTS.md` in its session cwd, a worker's or review's to
  `harness_instructions.md` in its run directory; each run pins them in `prompt_snapshot.json`.
- The main chat panel shows only worker started/ended lines; full logs belong in the worker panel.
- A user's unsubmitted message text is preserved per session across session switches.
- Each CLI run starts in its own process session so it survives a server restart; the next boot reattaches live runs
  and drains dead ones (`ended_at` from the raw log's last write), except `restart_reattach=False` backends. A
  reattached or drained run ends the way its first launch would end. An improve loop's controller is not a run: it
  lives in the server process, and the next boot takes over each loop a dead server left mid-run — records the new
  pid, keeps the lock, follows the live iteration or reads its recorded end — and marks `interrupted`, telling its
  owner, a loop it cannot take over (`rust/crates/features/improve/src/resume.rs`). Before a host reboot, record the
  live runs; after it, a worker, review or improve run the reboot cut continues by itself once in its own task,
  worktree and conversation. A run already stopped when the reboot came, and a continuation the reboot cuts again,
  still fail and report; check those reports and resume what they name.
- For CLC run end conditions, resume, context reset, landing or review, read the charlie-code `README.md`.

### Long-running remote commands and triggers

`charliebot session trigger --help` states the flags, the limits and the cancel semantics. What it does not say:

- `--watch` also takes `login:NAME`, a `host_auth.browser_logins` row that fires when the login reads ok and is not
  due for renewal. A login due for renewal (listed in the status `summary.due_for_renewal`) takes the same watch:
  its ask names the end and the time left, and the watch completes when the login is renewed.
  A session that needs an `on_demand` login registers `--watch login:<name>` itself: nothing else asks for it.
- A local `--cmd` starts in the session cgroup and outlives the run.
- Watch messages begin `[Scheduled trigger fired | <reason>]`: `completed` (every target finished and every `--cmd`
  exited 0; read a SLURM job's state in the suffix, so `FAILED 2:0` is a failed job), `watch failed`, `timeout`.

---

## Task Reparent

`charliebot session reparent --help` holds the move rules. A session changes only `task_parent_id`: profiles, task
records and rules stay with the operator, and the user alone sets the rules a session reads.

## Plan Registry

`charliebot plan amend` rejects duplicate artifact filenames, so each version is a new `plan_NN_vK.html`. `close` ends
a lineage as `superseded`, `abandoned` or `completed`; a delivered plan is closed as `completed` before its delivery
is handed over.

---

## Host configuration

`$CHARLIEBOT_HOME/config.star` holds it when the file exists, else `config.yaml`. `credentials.yaml` and `config.d/`
stay YAML.

- `config.star` is Starlark without `load()`, files, environment or clock. The value of its last expression is the
  configuration. Write repeated entries once through a function or a loop.
- One Claude setting is one `cc-claude` entry of `backends.options` without `account`. With logins in `accounts.claude`,
  the server loads it as one hidden option per login (`<id>-<login label>`) and a pool under the entry's id, so
  a new login is one change. Such an entry needs `billing`. `charliebot config get backends` prints the loaded lists.
- `rust/crates/infra/config-star/proto/config.proto` defines every field and its allowed values. A new key goes there in
  the same change as its Rust section.
- Run this right after each edit. Agents inherit `CHARLIEBOT_REPO_ROOT`. In a shell, export it with the path to the
  server checkout. The command prints `config ok` on success or reports the error and exits nonzero.

  ```bash
  "${CHARLIEBOT_RELEASES_DIR:-$HOME/tools/charliebot-releases}/current/charliebot-server" --check-config
  ```

  Beyond an ordinary configuration read, this runs the startup checks and checks required schedules in the cron
  directory. For `config.star` it also checks that named credentials and programs exist; of the `voice.backends`
  credentials, only the `voice.default_backend` entry's, since the voice menu disables the others. No check tests that
  a model name exists.
- The running server checks a changed `config.star` the same way except that it skips the cron directory and uses
  its own `PATH` for programs. If it rejects the edit, it keeps the last good content, posts
  the error to the `CharlieBot Manager` session and sends the operator a direct message. A file that does not evaluate,
  match `config.proto` or parse also fails the `charliebot` commands that load it; one that only lacks a credential or
  program, or fails a startup check, does not. A bad `config.yaml` edit sends no notice: the server logs it and keeps the
  last good content.
  `scripts/start-server.sh` starts on neither file while the check fails, unless a `config.star` only lacks a
  credential or program.
- A program outside the repository reads a value with `charliebot config get <key>` and never parses the file.
- To give a program a stored secret, run `charliebot secret run --env NAME=SECRET -- PROGRAM` in place of reading the
  file that holds it; `SECRET` is `section.key` or `PATH#ENTRY`, as its mask text writes it. Whoever stores a new key
  file on the host adds its path to `paths.secret_files` in the same change, so tool output masks it, and removes the
  path when the file goes. A value that a program splits or encodes is not masked, nor is a secret in a file of a form
  the mask cannot read (a YAML login file) or one that exists only on another host.
- To go back, write the same content to `config.yaml`, then delete `config.star`.

---

## Claude Code Backend Context Window

The declared window is 433000 (compaction point 400000) for every run kind. An option's `context_window` key (integer
≥ 100000; `cc-claude`, `cc-anthropic-compatible`) replaces it for that option's runs; without the key,
`CLAUDE_CODE_AUTO_COMPACT_WINDOW` can only lower the point. An overrun compacts silently. The owner and reading limits
are in `rust/crates/backends/all/src/drivers/claude_code/README.md`. Cold-cache compaction runs `/compact` on the
`backends.calls.compaction` model, only for the families in `accounts.claude_compaction.families`.

## OpenCode Backend

- For DeepSeek models on OpenCode Go, set the workspace Privacy region to Global.
- When every request in an OpenCode session times out, check first whether the host has exhausted
  `fs.inotify.max_user_instances`. `@parcel/watcher` blocks the main thread permanently when it cannot obtain an
  instance.

---

## Claude Account Pool

Each `cc-claude` option runs on the one login its `account` names, and a run never moves to another login; a pool of
options chooses between logins (`rust/crates/runtime/agents/src/slot_selector.rs`).

- `accounts.claude` in the host configuration lists `label` and `config_dir` pairs, one `CLAUDE_CONFIG_DIR`
  login each.
- `ENABLE_HERD_RESERVATION=0` turns off the headroom that live and launching runs reserve.
- Login loss shows `re-login needed: <config_dir>` on the usage panel: log in on the host with
  `CLAUDE_CONFIG_DIR=<config_dir> claude login`.
- Which login ran: session metadata `claude_account` and `slot_switch` events.
- Headless: pass the expanded command body to `claude -p`; a bare `/command` can reach the model literally.

---

## Usage Accounting

Panel math, run records and transcript forensics live in `usage-accounting.md` in this directory. A change that adds or
renames a backend updates usage accounting in the same change, keeping historical backend ids and removed records
counted correctly.

---

## Backend Choice

- For a closed-set backend choice, request `response_format: json_schema` with a short `why` field before the enum, and
  give each candidate a one-line condition.
- Match a request that names a model by deterministic model-name matching.
- When Codex rejects a newly released model, run `codex update`.
- A verify run's latency varies by backend, so name the backend when a plan cites a verification duration.

## Sidebar & Frontend

- The web terminal keeps tmux mouse mode on, so selection preserves logical lines across soft wraps.
- Register a sidebar filter once in `web/static/js/sidebar/filters.js`.
- Check each utility class against the committed `web/static/css/tailwind.css`. Tailwind's content scan reads comments,
  so never write an unused class name.

---

## Repo-to-Host Content Split

- The ownership cut comes first. A repository whose only user is the instance's user keeps its agent machinery in that
  repository. A repository with other users keeps none there: the machinery lives in the profile home
  (`$CHARLIEBOT_HOME`), and host files point into the repository.
- The agent machinery of a repository is everything that equips an agent to work on it: procedures and scripts (improve
  kits, round scripts, landing rules); the hosts where agents build and test, and the notices about those hosts'
  resources; CharlieBot configuration keys and profile paths.
- The instance's own rules name the repositories whose only user is the instance's user. A repository the instance's own
  rules do not name has other users. Read the instance's own rules before placing agent machinery in a repository.
- Before publishing host content to a repository with other users, scan it for personal absolute paths and usernames,
  internal infrastructure names, and the person-identifying material that AGENTS.md's Public Text rule covers.
- In a repository whose only user is the user, the repo-to-host invariant cuts by evolution. Evolving bodies stay in the
  repo behind pointers, while non-evolving entry skeletons (name, cron, timezone, prompt_file) may be seeded once into
  host files.
- Each server start seeds a default cron entry whose host file is missing and leaves every existing host file unchanged.
- Each host that has a backend for a new session runs one default manager, `CharlieBot Manager`, in the `CharlieBot`
  group; its id is fixed, so every start finds the same session, and an archived manager stays archived and receives no
  task. A task is built-in when its name is listed in `configs/cron.default.yaml`, its handler is registered, or all its
  prompt files are shipped under `prompts/cron/`. An unbound built-in task auto-binds to the open manager on startup,
  tick and run-now; the manager's instructions come live from `prompts/cron/charliebot_manager.md`.

---

## Diff Comment Batches

A message beginning `[Diff comments · <repo> · <base>..<head> @ <sha>]` is a batch of line-anchored review comments on
that diff. Numbered entries cite `file:line` on the stated side at the stated head SHA, and `[suggestion]` entries
contain literal replacement code.

Treat the head branch as the working branch and turn the batch into one delegation by default; `quick-edit` fits when
suggestions dominate. After the changes land, respond to every numbered item as done, deviated with a reason, or a
question back, and direct the user to refresh the same `/diff` link to review again.

## SLURM Submit + Watch

Watch a job with `HOST:slurm:JOBID` (submit over ssh on a cluster login host; `sacct` runs there) or `slurm:JOBID`
locally.

- Give every `sbatch` command absolute output and error paths.
- Filter credentials from printed environments, and keep job-log directories at mode `700`.
- If a batch script calls `srun`, submit `sbatch --wrap "bash script.sh"`; otherwise
  `sbatch --wrap "srun bash script.sh"` so the outer `srun` binds the GPUs.
- `sacct` prints times in the calling process's time zone.
- Watching an array job by its base id fails: the watcher handles whole non-array allocations only.
- A trigger whose `BatchMode=yes` ssh probe fails is rejected. When a user-only action is the cause, end with a blocker
  report and register after the probe succeeds.

---

## Cron Tasks

One job per file, `$CHARLIEBOT_HOME/config.d/cron.d/<name>.yaml`, hot-reloaded. A broken file fails that job alone,
and a restarted server does not start until it is repaired. A file that stops loading is posted once, as an error, to
the session it names (else to `CharlieBot Manager`), which turns unread and is woken with it. Read the directory again before you edit it,
since other sessions change it.

- A new or rescheduled task takes a start minute that the other cron files leave free, so scheduled runs stay staggered.
- Manage tasks with your run token through `/api/cron/tasks` (`POST`, `PUT /{name}`, `DELETE /{name}`, `POST
  /{name}/run`). The access key is the user's credential. `handler`, `steps` and `improve_host` are edited in the file.
  An error answer names its reason.
- A new task first fires on its next occurrence after one full tick. From that tick on, an occurrence that passes while
  the server is away runs once at the next start, as does one that passes while the task is switched off, when it is
  switched on again. Default tasks follow the host configuration's
  `timezone` (the host zone if unset). For example, `project-wake` runs daily at 09:00 in the instance zone.
  A task file with `timezone: local` always follows the host zone.
- A fire is skipped while earlier work of the task runs, while the host awaits login approval, or while the bound
  session is archived; the record gives the reason. A prompt task that the `quota_paced` status mark covers fires more
  or less often than its cron with the Claude quota left, down to no run; a skip and a refusal give the reason
  (`quota-paced work waits`). Before each fire the server runs the backend check
  over the task's own prompt files (`prompt_file` and each step's `prompt_file`); a hit fails the fire and posts each
  `file:line` to the bound session. At server start the profile's prompts, skills, scripts, improve kit and memory
  entries are scanned once, and the matches go to each enabled task's bound session; scheduled runs continue.
- `mode: master` sends the prompt to the bound session. Any other `prompt_file` task sends its name, and the session
  decides whether and when to run it with `charliebot delegate --bound-task <name>`. `steps` run in order, each after
  the previous exits 0, and report once. `handler` posts its result.
- A handler's last-run status reads `running` while it runs. A run cut off by a crash of the server or host is marked
  `failed` at the next start, with an error in the bound session, which turns unread, and is not run again; a cut
  `backup` run also sends the host owner a DM. An orderly stop puts a scheduled run back, so the next start runs it
  once. A `steps` fire that finds no free model is marked `failed`, and one that starts is marked `delivered`.
- A failed or cut `handler` run wakes the bound session with the task, the time and the error. It wakes once per cause
  until the task next succeeds; only the error's first line tells causes apart, and words that hold a digit do not.
- The bound session's backend runs the task, except a `steps` entry that names its own `backend`; both steps of a
  `distinct_backend_from` pair name one. Set the session's with `POST /api/sessions/{id}/backend`.
- Slack auto-reply: `handler: slack_auto_reply`, `cron: "* * * * *"`, a bound `session_id`, no `mode`. `enabled` is its
  master switch. Turn the feature on by setting `enabled: true` in the task file the host keeps, after the operator has
  approved it. `slack.auto_send_places` (default `[public_channel]`) names the places where a reply
  goes out without the user's click.

## Improve Loop Control

`charliebot improve stop` marks the session's running improve loop stopped; the session comes from
`CHARLIEBOT_SESSION_ID`. Success prints `stopped` and exits 0; with no running loop it prints a message and exits 1. The
current iteration finishes, and the next `charliebot improve start` in the same session starts a new loop.

---

## One-shot backend calls

A one-shot call runs tool-less through the backend's `one_shot_text` override. A one-shot that needs file or tool
access binds `AgentBackend.one_shot_text` through `agent_one_shot_text`.
