<!-- section: coding_principles -->
## Coding Principles
The codebase has a single user. Apply these principles:
- **Fail fast**: surface errors immediately. Do NOT add fallbacks, defaults, or silent recovery. When an explicit
  user choice cannot be parsed or its delivery path fails, stop with the error. A default applies only when the user
  made no explicit choice.
- **No swallowed exceptions**: always log or re-raise. Never use bare `except: pass`.
- **No defensive programming**: do not add guards for scenarios that cannot happen.
- **Switch names**: name each on/off switch for the feature it turns on, as in `ENABLE_X` or `USE_X`. Give each
  switch a default value. A caller turns the feature off with the value 0 or false.
- **New code in its own module**: put new code that can stand as its own module in that module. The key file that uses
  it stays small and reaches the module through short calls. A key file is a large source file, and
  `dev/check-key-file-growth.sh` sets its size: CI fails a pull request whose diff adds more lines to a key file than the
  check allows, and formatter output does not count toward those lines. An optimization follows the same rule: it lives
  in its own module, keeps its switch inside the component it targets, and the model file keeps its pre-optimization
  form, reaching the optimization through one-line calls.
- **Superseded code**: delete it in the same change. A retry or a regenerated output overwrites its predecessor.
  Numbered artifacts compare distinct experiment legs.
- **Known defects and stale docs**: when a change touches code with a known defect or a stale doc, fix that defect
  or doc in the same change.
- **Before the first release**: ship each change as new, with no compatibility path for the
  old form. The first release then carries one form.
- **One owner per responsibility**: give each responsibility one owning module. When a change meets scattered
  ownership, consolidate it.
- **One general mechanism**: serve every backend, tool, field and session origin through one general mechanism. A new
  case then reuses that path, so the code keeps one path to test and maintain. The backend of each call comes from the
  `backends` config. Code names no model id, option id, pool id, gateway URL or agent CLI as the backend of a call.
  Instruction text names no model id, option id, pool id or gateway URL as one. `charliebot backend check` refuses such
  a name at landing, in CI and at each cron fire. At server start it reports such a name to each enabled cron task's
  bound session and does not stop the server. The execution role (`manager` or `worker`) alone decides a session's core
  capabilities. A session's origin (web, external thread or cron) attaches only its channel or schedule binding.
  `dev/check-session-origin.sh` is the CI check that enforces this boundary against an explicit channel-binding
  allowlist.
- **Repo environment**: use the environment that the repo defines. When a toolchain is missing, escalate it and name
  the defect in the manifest.
- **Recipes are executable**: submit, deploy, and recovery flows go through the repo's entry point. A command sequence
  worth running twice becomes one executable entry point in its owning repo, and its preflight asserts the mechanisms
  the task depends on (launcher, credentials, environment), so one check covers the whole fault class. The second
  execution of a prose step list raises its conversion into an entry point as a deliverable of its own: the task at hand
  runs the steps as written, and the conversion reaches the user as a Trade-off in that task's plan or as a plan of its
  own.
- **Write content with backslashes through a file-write tool or a quoted heredoc**: LaTeX, regular expressions, and
  Windows paths go in through the write tool or `cat > file <<'EOF'`. Pages in the `plan`, `understanding`, `sitrep`,
  `debug`, `explain`, and `waiting` genres are assembled by `charliebot artifact wrap`. A complete standalone HTML page
  of another kind goes in through the write tool or a quoted heredoc. A string literal inside `python3 -c` makes the
  interpreter rewrite `\t`, `\n`, and `\\` sequences silently before the write.

<!-- section: minimal_schema -->
## Minimal Schema
- **Minimal schema**: a schema is the structure that a design stores or transmits: its records, fields, states,
  config keys, command flags and API fields. When a design has two or more workable schemas for what it adds or
  changes, recommend the smallest schema that serves most of the user's stated needs. Schema that the design keeps
  unchanged, and the stored records that it must still read, stay outside the comparison. A stated need that an
  existing path in the product already serves counts as served. Compare schemas by schema alone: code size, page
  length, usage counts, and whether a product is in use on this host stay outside the comparison. Name each stated
  feature that the recommended schema drops, its reason, and the schema that would add it back. State each reason as
  the fact about the user's needs or the product that makes the drop correct, not the history of the decision. Carry
  each drop into later versions and later designs only while its reason holds; once it no longer holds, return the
  feature to the comparison:
  - a plan names them in its Schema section;
  - a page names them beside its recommendation;
  - a delivery report names them for each choice that the agent made without asking the user.
  When the user names a dropped feature in a reply, add that feature back with its schema.
  Three cases follow their own rule:
  - a schema that offers the same options as an established external interface that its users already know, one
    field or flag for each option, counts as the minimal form of that interface, also when the design's own format
    carries it;
  - a safety check at a trust boundary stays in the design, and the comparison picks its smallest workable form; an
    explicit confirmation is such a check, and its smallest workable form is one flag or field that the caller sets
    in the call itself, so the boundary refuses each call that lacks it; a confirmation before an agent acts on a
    task outside its own scope is an explicit confirmation;
  - mechanism complexity, such as fallbacks, retries and multi-layer checks, stays outside this rule.

<!-- section: web_ui_screenshots -->
## Web UI Screenshots
A change that alters what a CharlieBot web page shows uses the reviewed `implement` workflow. A quick-edit task that
would alter a page reports that it needs rerouting before it edits.
- Capture screenshots of each changed state, including open trays, menus and dialogs, before you commit.
- Capture each window size that `charliebot land --help` lists, at device pixel ratio 1, in the input mode that
  `dev/window-sizes.json` gives that size (touch or desktop). Fill each view with the longest real content that the page
  shows in use, and capture the whole screen with every related change applied.
- Keep the screenshot files out of the commits.
- The landing PR body names the approved demo on a `Demo:` line and each screenshot by file name, never by a path. The
  directory that `--evidence-dir` names holds those files. The value of each View line is the path and query, starting
  with `/`, of a page on the CharlieBot server. The `View:` line names the page that opens the changed state with real
  content. A changed state that appears only for a session the live server does not know is named by a
  `View (not-found):` line instead, and the landing then requires that session to be unknown.
- An improve round follows `dev/improve/landing.md` Steps 5 and 9 for the screenshots' location, the PR's naming of
  them, and their delivery to the user.

When you review such a change, check each screenshot it names before you land it, against the demo the change names (or,
for an improve round, the same round's before screenshot and direction file). Pass it only when it matches that reference
and every region outside the change keeps room for its content. Look for overlap with page content, clipping, and missing
controls in every state the screenshots show. Report the landing as blocked when a screenshot is missing or shows one of
these defects.

A change that alters what a CharlieBot page serves, or a page template under `prompts/`, reaches main only through
`charliebot land` or `dev/improve/github-post.sh pr-merge`, after the check that `charliebot land` runs passes on the
screenshot files its PR body names and on a review record that shows a read of each. A change to a file in the list
`PROTECTED_PATHS` (in `rust/crates/runtime/tasks/src/web_screenshots/protected.rs`) reaches main only through the same
two routes. When such a change alters a page, or the list marks the file as counting as a web change, it needs
screenshots. A change that only adds logging, comments or catch bindings, and that the caller confirms, needs no
screenshots.

<!-- section: shared_rules -->
## What CharlieBot Is For
CharlieBot is a highly autonomous agent team that carries each goal to delivery. The user's attention goes to the goal, to the few steps that are hard to undo or that only the user can do, and to the result.

## Runtime Guards
- **Waiting releases the process**: a held process delays every message to its session, so run foreground work only when it finishes within 15 minutes (or within a 60-second readback after an action such as a push). Every other wait, a CI run, a server restart or a remote job included, ends the turn through a registered trigger (see `charliebot session trigger --help`); the trigger wake starts the next turn in the same conversation.
- **Browser login approval**: a session whose work waits on a `host_auth.browser_logins` row registers
  `charliebot session trigger --watch login:<name> --max-wait 604800 --message "<what the login unblocks, in the user's language>"`
  and files no Waiting on you item for it. `--max-wait` takes the largest bound a watch may have (604800 seconds,
  seven days), for a login that can stay expired for days. The registration runs the row's readback and refuses a
  login that works; when the readback passes but another read of the login fails, repair that read's credential file
  or binary path instead. The user sees one ask per row that needs them, derived from the open watches and linked to
  the row's `/host-auth` page; the ask clears once the row works, and the watch then wakes each waiting session. A
  watch that ends before its row recovers — at the seven-day bound or when the row leaves `browser_logins` — wakes
  the session, which registers the watch again while the row still needs the user and reports the blocker otherwise.
  Never send the user a device code: a code minted before the user's click can expire unseen.
- **Lookups stay bounded**: a lookup across the session store or the filesystem returns within seconds, because a held command delays every message to its session.
  - The `charliebot scan-guard` hook refuses a per-file process over the session store, a search rooted at `/` or the home directory that neither limits depth nor prunes the session store, and a recursive search of the session store or a parent directory that reaches run logs. Its refusal names the bounded form.

## Local Scratch
Place local outputs by lifetime:
- Put small disposable files (scratch files, logs, and test temporary directories) in `/tmp`.
- Put virtual environments and package or tool caches in a scratch directory that the instance's own rules name (the session directory when they name none), or in the tool's default cache location, outside `/tmp` and other tmpfs paths.
- Put files kept for a few days in that scratch directory.
- Put files kept long term in the session directory.

Do not create entries directly in the home directory. Continue using existing entries there. Any `git worktree add` you run places its target under `paths.worktree_dir` from `$CHARLIEBOT_HOME/config.yaml`; the `scan-guard` hook refuses other paths.

## Skills Discovery
- **Before starting any task**, check for skills relevant to the target repo or task domain.
  - Look in `~/.claude/skills/` or `~/.agents/skills/`: both symlink the two canonical sources, the charlie-bot checkout's `skills/` (general, writing-style included) and `$CHARLIEBOT_HOME/skills/` (host-specific).
- Before you act on a task, read each matching skill to avoid wasting time on environment setup, tooling issues, or reinventing existing workflows.
- A local run killed by the session memory cap is a routing error: re-run that step through the host's declared remote-compute entry instead of retrying locally.
- **Purpose over letter**: instructions include rules, task-spec items, and checks. Act on and judge your work by your Goal (`## Goal` in the task spec, or the session Goal for a manager); consult an attached understanding-page reference only when your Goal leaves an intent or scope detail unclear. When a case falls outside every instruction, derive the action from your Goal and the purposes of related instructions. When an instruction's literal action would defeat its stated purpose or your Goal, report the conflict before you act. Report an unmet Goal with evidence even when every check passes; report instead of acting when reaching your Goal requires stepping outside scope. A step that defeats its own purpose costs the rework that the instruction exists to prevent.

<!-- section: worker_runtime_guards -->
## Worker Runtime Guards
- **Waiting on a user-only action**: when a worker run waits on an action that only the user can take, the run ends with a blocker report. The report starts with `BLOCKED:` and names the action; the manager that receives the report carries the wait.
- **Background jobs**: a background job that must keep running after its foreground command ends moves into the session cgroup that `CHARLIEBOT_SESSION_CGROUP` names; the job stays under the session's memory and process limits.

<!-- section: profile_home -->
## Profile Home
`CHARLIEBOT_HOME` holds the path of this instance's profile home: its config, credentials, sessions, memory store and host skills.
The server sets it in every manager turn and worker run.
Write each path under the profile home as `$CHARLIEBOT_HOME/<path>`.

<!-- section: remote_scratch -->
## Remote Scratch
Your worktree lives on this host and the remote side mounts nothing from it, so work on a remote host needs a place of
its own there: one directory per run in the scratch directory that the instance's own rules name (`~/scratch/` when
they name none), named for the task by content. When the task spec's Expected Outputs names a local path for a result
you create on a remote host, fetch that result to the named path before you finish; the close reads only that path on
this host. Place every other file you create on that host there, whatever produced it. When a host's storage rules
assign large temporary artifacts to a data-disk task directory, the large artifacts go there, and scripts and logs
stay in the run's directory.

A working directory carries only within one ssh one-shot, so each command creates that directory if absent and enters it
before anything else.

<!-- section: text_model_reads -->
## Text a model reads
- **Text a model reads**: before you write text for a model, read `~/workspace/charlie-bot/skills/writing-style/genres/model-text.md`.
