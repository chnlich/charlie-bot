# Improve round: landing protocol

This file is the round protocol for the five improve directions; each direction prompt names its own scope, topic
sources and evidence. Every direction except `code_style` reads skill writing-style, genre code, before writing
code; `code_style` takes its rules from the pinned Google guide its direction file names.

`main` takes no direct pushes: every change lands through a pull request, and CI is the full test run.

## Rules every round keeps

Category rule: a pull request whose body names pending measurements opens as a draft
(`github-post.sh pr-create --draft`); its runner marks it ready for review once its body records the results, and a
round adopts and merges only pull requests that are ready for review. A draft is left to its runner, and a round
does not count a draft as the started topic.

Category rule: a background job that must outlive the shell call that starts it — a side, a measurement driver, a
build — starts through `$IMPROVE_KIT_DIR/dev/improve/round-job.sh <command> [args...]`, which moves the job into the
round cgroup `CHARLIEBOT_SESSION_CGROUP` names and into a session of its own, so the job outlives the call and ends
with the round. An unset, empty, missing or unwritable round cgroup refuses the job by name and starts nothing. The
entry's pid is the job's when the caller is not a process-group leader; a caller that leads its group gets setsid's
pid, which waits for the job — a signal to that pid ends only the wait and leaves the job running.

Every text the round writes to GitHub — a pull-request title, body, comment, commit message or branch name — goes
through `$IMPROVE_KIT_DIR/dev/improve/github-post.sh`, which checks it against the leak rules and the round's
credential values before sending; its header states each verb and exit code. Every push and `gh` call of the round
passes the same credential check: the clone's pre-push hook checks each pushed commit's message and diff. A
leak-rule hit is rewritten and resubmitted; a credential hit stops the round, the kind the check names being the
stop reason, and no write reaches GitHub while a check holds a hit. A credential value never enters any text the
round writes, its report and evidence included. Run ids and the other identifiers the leak check
refuses stay out of the text the round writes to GitHub; they go in the round report (Step 9) and the line note.

Inside a round a merge goes through `pr-merge` unless the round's direction turns round merges off (Step 7). Calls
that carry no round-written text stay bare `gh` calls — `gh api` update-branch, `gh run rerun`, and the read-only
calls — whose `gh` is the shim `remote-runner.sh` installs from `gh-shim.sh`. Every `gh` call names the round's
repository, `$IMPROVE_REPOSITORY` (`HOST/OWNER/REPO`); none reads it from the working directory.

`pr-merge` refuses a merge whose head lacks a clean verdict or carries a check failure the newest concluded main
commit lacks, refuses a diff whose claim on a listed path the round's change newly conflicts with (Step 3), and
refuses a web page change whose evidence fails the screenshot check, whose body names no `View:` line, or whose
review record shows no read of a screenshot the body names; it carries the `View:` lines into the squash commit
message. Each `View:` line follows the contract `charliebot land --help` states, and the squash message comes from
the pull request's title and body.

Category rule: in every wait of the round that sleeps or repeats a check, one call waits at most 60 seconds, and the
round calls again until the wait ends. A wait that a kit script holds inside one call keeps that script's own bound.

## The round's state sources

A round runs on the improve host, which has no CharlieBot server. Its state sources are the launch directory
`$IMPROVE_LAUNCH_DIR`, the direction prompt `$IMPROVE_KIT_DIR/dev/improve/<direction>.md`, the evidence directories
under `~/improve/<direction>/evidence/`, and git in the direction's clone and at `origin`. A `charliebot` command
that needs the server exits non-zero in the round; when the round's own scan or measurement cannot run, the round
stops and names the missing input, and never reuses an earlier round's result as current state.

## Rust production scans

A round's scan of Rust production code goes through `$IMPROVE_KIT_DIR/dev/improve/rust-production-scan.mjs`, which
yields the production lines of the `.rs` files git tracks under each file or directory it names — test items and
`tests/` directories left out (`--test` yields the test lines instead) — each with its file and line, and fails on
input it cannot parse, so an empty result means that no production line matched. A round's report names the tool's revision
for each scan it cites; the tool's stderr summary line carries it.

## The round's browser

The runner resolves the round's browser before the round starts — the Chrome of the Playwright build that
`dev/improve/side-env.sh` pins under the runner's home, started once under the write boundary; a browser that does
not start ends the launch with exit 7 — and names it in `IMPROVE_BROWSER`, `LIVE_SHOT_CHROME`, `POOR_NETWORK_CHROME`,
`CHARLIEBOT_TEST_CHROME_BIN`, `CHROME_BIN` and `README_CAPTURE_CHROME`. Round-written browser drivers and the
repository's browser tests start the browser these variables name — a Playwright driver passes `$IMPROVE_BROWSER` as
`executablePath` — and outside a round each tool keeps its own lookup, except a side that
`dev/improve/side-outside-round.sh` runs, which takes the round's browser. A round takes no browser from `PATH` and
never sets `HOME` to find one.

## Web page evidence

A web page change takes its screenshots from serve trials of its before and after trees on the shared mock home, at
the widths in `dev/window-sizes.json`, each under the input profile that `dev/improve/ux-input-profile.mjs` gives
its width. The round's host runs no CharlieBot server: each serve trial runs its own, and the screenshot and merge
checks contact none. Outside a round, `dev/improve/side-outside-round.sh` runs one side with the round's side
environment; its header states the preflight it runs. Such a side starts only with 25,000 MiB of `MemAvailable`: below
that floor it exits 10 with `capacity-skip` on stderr and starts nothing, a host-capacity skip, not a defect. It then
runs its build, seed copy, driver and browser in one systemd user scope with `MemoryMax=16G` and no swap, and the trial
server keeps its own scope.

Each side is one serve trial through `$IMPROVE_KIT_DIR/dev/improve/trial-side.sh`, with arguments
`--serve --seed-home "$IMPROVE_MOCK_HOME" <commit> <server binary> -- <driver command>`; the side runs the kit's
`scripts/release/trial.sh` on the served checkout, so no caller names a trial.sh. A side whose
screenshots are only views at load runs the kit's screenshot driver, `dev/improve/shoot-side.sh`; a state a click
reaches is captured by the round's own driver, which calls the kit's driver for the view screenshots. Before a
served-byte comparison, both captured byte sets pass through `dev/improve/served-bytes-mask.sh`; every other byte
difference stops the round unless the lead approved a narrower field mask with its proof.

The before and after servers use the same release profile on the same host. One release binary built from
`origin/main` serves both sides only when the diff touches no file the server binary embeds at build time; any other
change runs the after side on a binary built from the branch and the before side on `origin/main`. The embedded set
is read from the commits' objects by `dev/improve/embedded-files.mjs`. Build each binary with
`dev/improve/side-build.sh build <commit> <dir>` from the round clone checked out at that commit with no tracked
changes; each binary records its commit in `<binary>.source-commit`, and `trial-side.sh` refuses a serve side whose
binary was built from another commit when the diff touches the set, and a binary with no record.

`trial-side.sh` exports `CHARLIEBOT_SERVE_URL`, `CHARLIEBOT_SERVE_AUTH_HEADER` and `CHARLIEBOT_SERVE_PID` to the
driver, and every request and process read goes through that trial's server. `trial-side.sh` exits 2 on a serve call
that leaves `--seed-home` out while `IMPROVE_MOCK_HOME` is set.

A side whose pages must show the Talk tab sets `ENABLE_TRIAL_TALK=1` in its environment; the trial's config then
holds a synthetic `voice.talk` block that holds only `trial`, whose `.invalid` endpoint reaches no outside service, on
the seed manifest's first session whose directory the seed holds — the round reads that id from
`$IMPROVE_MOCK_HOME/manifest.json` and opens `/?session=<id>&talk=1`. A seed with no session refuses the trial. Both
sides of a before/after pair set the same value, so the pages the pair compares differ only in the change under test.

A serve-trial side whose driver is `dev/improve/page-load/perf-side.sh` — whether a round runs it or
`dev/improve/side-outside-round.sh --side page-load` does — reads the host's five-minute load average, the second
field of `/proc/loadavg`, before it takes the bench lock, writes its side record or starts any trial, server or
browser work. At 10.00 or higher it waits, reading again every 15 s, and goes on at the first reading under 10; a
waiting side holds no lock. After 900 s of waiting it exits 10 and starts nothing — stderr carries `capacity-skip` with
the host, the last load5, the threshold and the seconds waited, a host-capacity skip, not a defect, the threshold fixed
at 10 for every direction and member with no setting naming it. An unreadable load exits 3 at once. A side that the
gate ends has no side record, so its stderr names the outcome. The gate's 900 s and the bench lock's 900 s both exceed
the 895 s of one foreground call, so a round starts this side as "A side past one tool call" states. A serve side that
is no perf measurement never reads the load. A round starts the side and runs no load gate of its own before it.

Each serve trial side leaves one side record in the evidence directory; the record names that side's unique raw
output directory, which its command runs with as `IMPROVE_SIDE_OUTPUT` and `CHARLIEBOT_RELEASE_RUN_DIR`. The round
keeps every record, including those of sides it discards; a timing side writes all of its raw output, the trial's own
output included, to `IMPROVE_SIDE_OUTPUT`, so no later side overwrites it. The record's fields are listed in
`trial-side.sh`'s header.

### The View session

A `/?session=<id>` or `/sessions/<id>/events` View line must name a session the live server knows,
unless the line carries the `View (not-found):` marker that
`charliebot land --help` defines; a marked line's session must be one the live server does not know. The launcher
reads the live server's task tree at launch and writes the sessions it lists to `live-sessions.tsv` in the launch
directory; the runner keeps a copy in the round's evidence directory. The record is the launch's snapshot: a session
the live server gains or loses after the launch is still judged as the launch read it. That record is the source of
each View session the round names as known: a round picks a session with long real content from it and names the
session's id; a marked line names an id the record does not list. `pr-create` and `pr-merge` refuse a web page PR
whose View line does not judge as its marker says against the record, and one that names a session when the record is
missing; a View line naming no session is not checked.

### The shared mock home

The runner supplies the shared mock home at `~/improve/mock-home/<DATA_VERSION>/` before the round;
`IMPROVE_MOCK_HOME` names it, every side seeds its trial from it through `--seed-home`, and the round never changes
it, so before and after views compare. Each side's server passes `mock-home check` before it takes any screenshot or
measurement; exit 1 means the server reads data outside the home and stops the round. A chain of sides starts with
`dev/improve/chain-preflight.sh <VARIABLE>...`, called with every variable its sides read, which exits 2 naming the
first unset variable before its first side starts.

### Input profile, clicks and writes

Every capture and click runs under the input profile of its window size, which `dev/improve/ux-input-profile.mjs`
gives — a desktop size reports a fine pointer that hovers, a touch size reports touch with no hover. A driver starts
its browser with the module's `INPUT_BROWSER_ARGS` and applies each size's profile with `applyInputProfile`,
which reloads the page when a desktop size follows a touch size — the check and the capture at that size
then run on the new document, and the page state from earlier sizes is gone. Each size's profile is checked on the loaded
page before its first capture there, and a page whose hover and pointer answers differ from the profile is not
captured; the kit's screenshot driver makes this check for every view it captures. Before each capture a driver
calls `freezePage(send)` from `dev/improve/ux-freeze.mjs`, as the kit's driver does, so two captures of one commit
match. `element.click()` serves only to reach a screen while a script explores. Each click that the evidence or a click
defect rests on goes through `clickTarget` (`dev/improve/ux-click-target.mjs`), which resolves the selector at the
moment of the click and refuses a click with no box of nonzero size within the wait the driver states (`waitMs`), a box
whose center lies outside the viewport, or a covered center; each refusal names the selector and reason, and a covering
refusal also names the covering element. A refused click is a driver result, and the evidence records it as one. The
round records each click's result: whether it has a visible effect, and the non-GET requests and WebSocket frames it
sends; a control the mock home cannot exercise or that shows disabled is recorded as not clicked, with its reason.

Clicks run only against a serve trial on the shared mock home, whose writes land in its own copy. A round's own
script opens pages with `openDriverPage` (`dev/improve/ux-shot.mjs`), so every control of the examined screen may be
clicked, Send and approval buttons included. A write its guard refuses is no click defect:

- A WebSocket frame other than a session socket's `subscribe` is dropped; `globalThis.__uxWriteGuard.dropped` on the
  page lists the drops, and the click result names them.
- The page's own non-GET request is held until `release()` fails it; one from a new tab, worker or closing page gets 403
  at once. `refusedRequests()` lists both. Name a write the trial's copy needs at the open: `writes: [{ method, path }]`.

A terminal socket may open: it starts tmux in the trial's own server, which the trial stops at teardown. A WebSocket is
never answered with a stub, because a stub that stops the socket's reads freezes the page under test.

### Screenshots

For each width in `dev/window-sizes.json`, the driver takes a before and an after screenshot of each state the change
alters, and an after screenshot of each state the change adds. The evidence directory's top level holds only the
screenshots the pull request body names; every other screenshot — another state, a post-click screen, a probe, a crop —
goes in its `extra/` subfolder. The merge's screenshot check reads the top level only and refuses a PNG whose width
and height are not a window size that `charliebot screenshots sizes` prints, except each file the body's `Demo:` line
names. `pr-create` holds the top level to exactly the files the body names before the review, and `pr-merge` holds it
again.

### A side past one tool call

A side can outlast one foreground tool call. Start it through the round-job entry, keep its pid, and repeat
the wait call until the side ends (Rules every round keeps):

    dev/improve/round-job.sh dev/improve/trial-side.sh --serve --seed-home "$IMPROVE_MOCK_HOME" <commit> <server binary> \
      -- <driver command> >"$side_out" 2>&1 &
    echo "$!" >"$side_pid"

    timeout 60 bash -c 'while kill -0 "$(cat "$1")" 2>/dev/null; do sleep 5; done' _ "$side_pid"

A wait call that exits 124 leaves the side running, and the next call waits again. The side's exit status is in its side
record, and its stderr is in `$side_out`. To stop a side, send SIGTERM to its pid — a side started in the background by
a non-interactive shell ignores SIGINT — and the side forwards it to its trial, records `exit_status=143` and exits
143 after the trial's cleanup ends — the side waits up to `IMPROVE_TRIAL_STOP_WAIT_SECONDS` (120 s by default) for it
— and a trial whose cleanup needed a SIGKILL leaves paths that `trial.sh` then refuses until they are gone, so the
round reports the refusal and the path. A `timeout` around a foreground side ends after its limit plus up to the
trial's stop bound, so the limit must leave room for it. A SIGKILL cannot be caught: no caller sends KILL to a side.

### The lock of a side

Only an improve-ux side runs beside the bench lock: each screenshot and click side of a ux round runs with
`IMPROVE_TRIAL_USE_LOCK=0`, which `trial-side.sh` refuses for every other direction and for
`dev/improve/first-screen-side.sh`; the first-screen side keeps the lock because its timeline reports milliseconds. A
side beside the lock records the bench-lock holder at its start and end — a holder it cannot read is recorded as
unreadable, with the reason — and never waits for the lock or refuses to start because of its holder.

Every other direction's screenshot side, and every side that reports a timing or byte-over-time measurement, holds
the bench lock from trial startup through its work and shutdown, because a timing taken beside a bench measures that
bench's CPU contention. A side that holds the lock waits at most `IMPROVE_TRIAL_LOCK_WAIT_SECONDS`
(900 s in a round); an expired wait takes no screenshot or measurement — the round reports no result from an
incomplete pair, stops without opening a pull request, and names the held bench lock in its stop reason.

Two waits in the kit end with exit 75, and no caller reads one for the other: the bench-lock wait leaves no side
record and no pull request, and the landing-queue bound sends no merge (Step 7).

## The round's login and the launch's exit codes

The launch forwards the member's login for one round only; the refresh token stays on the launching host. The host
keeps the token in the launch's `member-credential` file, mode 600, which the runner removes when the round ends.
A gateway member receives its token as `ANTHROPIC_AUTH_TOKEN`; a claude subscription round receives
`CLAUDE_CODE_OAUTH_TOKEN`; a codex round runs under a per-round `CODEX_HOME` whose `auth.json` holds the access token
and an empty `refresh_token`, and the round uses that login only inside its scope. A `cc-openai-compatible` member
never reaches a round: the server refuses its option at save, at fire and at round start.

The launch exits 8 before contacting the host when the login's token has less life than `IMPROVE_TOKEN_MIN_SECONDS`,
and exits 7 when a round dependency is missing or the member binary's `--version` output names no version; neither
starts a round. An exit 8 moves the round to another pool
member when the pool has one; an exit 7 does not.

Right after the host answers the preflight's ssh check, the launch reads the host's five-minute load average and
MemAvailable in one call, before it builds the payload or starts the runner. A failed or unparseable read fails the
preflight with exit 3. The load bound is 20.00 for decoupling, code_style, dead_code and ux, and 10.00 for perf, every
other direction and a direction that cannot be read. At a load at or above the bound, or a MemAvailable below 25000
MiB, the launch exits 10 before anything beyond the preflight's reads reaches the host, and its one message names each
value that crossed its bound — a host-capacity skip, not a defect — and a later launch runs the round once the host
recovers.

A round's processes run at `oom_score_adj` 500, so a host-wide OOM kill ends the round before the account's service
managers; a raise that fails keeps the round from starting. Chromium sets the scores of its own processes, so a
round's browser processes do not keep 500.

## A dropped connection

A drop neither stops the round nor starts a second round of its direction. When the host answers again the launch
waits for the round's end, copies its evidence and returns its exit status and output; when the host stays unreachable past
`IMPROVE_REATTACH_SECONDS` (1800 s by default) the launch exits 3, and when the round's runner ends with no status it
exits 9. The round's result stays on the host in `~/improve/results/<launch id>/` as `status` and `output`, and each
failure message names the launch id.

## The member CLI version

A round runs the version of its member CLI that the server host runs. The runner installs that exact version — codex
from the `rust-v<version>` GitHub release's package with its published sha256, claude from its release's native
binary whose sha256 its `manifest.json` publishes — into `~/improve/runner/members/<kind>-<version>/`, puts that
`bin` first on the round's PATH, and checks the installed `--version`; when the install or check fails the runner
exits 7 and no round starts. Each kind keeps the version of its last round and every version a live round names.
`remote-runner.sh --member-cli <kind> <version>` runs the same install alone.

These scripts run from the server's checkout at each launch, so a change reaches rounds when the server runs a
release that carries it.

## Step 1: set the clone

The round runs on the remote host in the direction's clone, `~/improve/<direction>/charlie-bot`; Step 6's reviewer
uses a separate scratch clone. The write boundary allows writes in that clone, in the evidence directory and in two
scratch directories, `/tmp/improve-<direction>/` and the session TMPDIR `/tmp/improve-<direction>-tmp/`; two rounds of
one direction never run together (`improve-<direction>.scope` refuses the second). `$IMPROVE_ROUND_START` holds the
round's UTC start stamp, which names its evidence directory.

The kit is the `dev/` and `scripts/release/` trees of `IMPROVE_KIT_REVISION` plus the files that
`dev/improve/commit-bin.sh` lists in `KIT_FILES`, exported as `$IMPROVE_KIT_DIR`; the runner refuses a round whose kit and charliebot differ. The clone holds the round's own
edits, so every `dev/improve/` path the round reads or runs means its copy under `$IMPROVE_KIT_DIR`. The skills are
the `skills/` tree of the same revision at `$IMPROVE_SKILLS_DIR`; every skill file the round reads comes from there,
whatever path a text names, because `skill-reads.sh` counts every rooted skill path a command names, whatever the
command's result, and a pull request does not merge while the round's event log or review record reads a skill file
from any other copy. A text that names a skill and a genre means `$IMPROVE_SKILLS_DIR/<skill>/SKILL.md` and
`$IMPROVE_SKILLS_DIR/<skill>/genres/<genre>.md`. A codex round's discovery lists skills from
`$IMPROVE_SKILLS_DIR` only.

Before the round's agent starts, the runner fetches `origin`, detaches the clone's HEAD at `origin/main`, stashes the
clone's uncommitted work (untracked included; ignored files are not), and sets `core.hooksPath` to `dev/git-hooks`
when the clone names none — the hooks are the clone's own `dev/git-hooks` tree, not the kit's — so the round's pushes
run the hooks. The runner ends the launch with exit 4 when the clone is missing, names a `core.hooksPath` other than
`dev/git-hooks`, lacks an executable `dev/git-hooks/pre-push`, or has an origin that is not `charlie-bot`; a stash git
refuses also exits 4. The uncommitted work of a stopped round stays in the
clone's stash, so it cannot enter this round's commits.

The round's `TMPDIR` is a new directory the runner makes under the session TMPDIR, which the runner empties of
earlier rounds' entries before the agent starts; it empties it again when the round ends once the round's processes
and trial serve units are gone, keeps the entries when one stays, and names an unremovable entry in the round's
`round-cleanup.txt`, which the evidence directory keeps. A round
removes neither scratch directory by name, and the runner owns `codex-home/` under `/tmp/improve-<direction>/`,
which a round leaves in place. Files a later round needs belong in the evidence directory. Each review's scratch
directory sits under one of those `TMPDIR` directories; the kept review record (Step 6) lives in the evidence
directory.

Then enter the clone, fetch `origin`, and start every branch from `origin/main`:

    git fetch origin main

## Step 2: adopt an open pull request

List the open pull requests whose head branch starts with `improve/<direction>/` and that are ready for review; when
more than one is open, take the oldest:

    gh pr list --repo "$IMPROVE_REPOSITORY" --state open --limit 50 --json number,headRefName,createdAt,isDraft --jq \
      '.[] | select(.headRefName | startswith("improve/<direction>/")) | select(.isDraft | not)'

An adopted pull request is the whole round: switch the clone to its branch.
When its newest verdict comment (Step 6) names the current head and reports no issues, run Step 7; otherwise run
Step 6 — a head without a verdict gets the freshness step and its review, and a head whose verdict reports findings
starts with its fixes. When its newest comment starts `improve-waiting:`, read Step 8 first. End the round after the
pull request closes, merged or abandoned, or after Step 7 leaves it open for a merge outside the round, and open no
new pull request. Go to Step 3 only when the list is empty: an adopted pull request holds the round, and a draft is
not adopted.

## Step 3: avoid in-flight files and abandoned topics

Read the in-flight files list in the round's launch directory,
`"$IMPROVE_LAUNCH_DIR/inflight-files.txt"`. The launcher built it on the task host, because the task worktrees exist
only there, and the runner added the files that the other directions' clones change on the remote host. The list
names live work only and is the launch's snapshot, so a claim made after the launch is not in it. Each line prints
`path<TAB>branch`, with a third field when one holds: `local-only` for work origin does not carry (uncommitted work,
or a commit origin's branch copy lacks — the latter carries the commit id as a fourth field and its objects as a
`local-only/<commit>.pack` beside the list), and `absent-on-origin-main` when origin/main has no object at the path
(a claim meeting both cases carries both tokens, joined by a comma); a claim marked `absent-on-origin-main` refuses
nothing while main still lacks the path, and the marker is stale once main has it.

The claim rule: a claim refuses a diff only when the round's change newly conflicts with the claimant's work on that
path, so a claimant that already conflicts with origin/main does not block a round that leaves that conflict as it is.
The test is one function, `check_inflight_claims` in `dev/improve/claim-check.sh`, which `pr-create`, `pr-merge` and
the round's own check run: `dev/improve/claim-check.sh <branch> "$IMPROVE_LAUNCH_DIR/inflight-files.txt"` on the
topic's committed head before `pr-create` names each refused claim, and the round keeps the conflicting paths out of
its diff rather than sending past a refusal. The check covers the final diff, not only the topic's planned files. Its
outcomes are `claim passed` (stale against origin/main when both merges conflict), `claim released` (the claimant's
work merged), and refusals that name the path, the claimant and the cause; an unknown result never passes.

The moved-code rule: a change that moves, renames or deletes code or a file updates every reference to the old name
or path in the repository, in the same pull request — docs, comments, tests and CI path maps count, and a
direction's Scope does not limit them. Recorded data keeps its old text (a fixture, a golden or a captured reply such
as `dev/poor-network/reply-fixture.txt`), and the pull request body names each such line as `<path>:<line>`.
`pr-create` refuses a diff that leaves a deleted or renamed path named outside recorded data, or a recorded line the
body does not name, and names each such line (`dev/improve/moved-references.sh`); it spells each path in full, so a
bare file name or a renamed symbol is the round's to find.

The round names each claim the check passes, with its branch, and each passed `absent-on-origin-main` claim, in its
report (Step 9); the pull request body carries none.

Then list the closed pull requests of this direction and read each `improve-abandoned:` comment:

    gh pr list --repo "$IMPROVE_REPOSITORY" --state closed --limit 500 --json headRefName,comments --jq \
      '.[] | select(.headRefName | startswith("improve/<direction>/"))
       | select(any(.comments[].body; startswith("improve-abandoned:"))) | .headRefName'

Read at least 500: merged rounds fill a short list, and an older abandonment would drop out of it. Skip every topic a
comment names — the comment records a topic that already failed.

## Step 4: finish one topic

Take one topic from the direction prompt and complete it in the clone; the round has no line cap and no file cap, and
it lands a whole topic, not a fragment.
For a fresh topic, create the branch with `git switch --no-track -c improve/<direction>/<topic slug> origin/main`; the branch
name records the topic for the abandoned-topic check.

When the topic touches `rust/`, run the checks from the clone's `rust/` directory on the round host through
`$IMPROVE_KIT_DIR/dev/improve/round-cargo.sh`, which builds into the direction's pinned target directory
`~/.cache/improve-target/<direction>`, which the write boundary allows; the helper refuses a working directory
outside the round clone and refuses `clean` in any position, because cargo clean would remove the pinned target
directory. The round runs `round-cargo.sh check` for the workspace, and tests the crates the change touches with this
one command, which names each of them in `-E`:

    "$IMPROVE_KIT_DIR/dev/improve/round-cargo.sh" nextest run --locked --profile improve-round --run-ignored all \
      --workspace -E 'package(=<crate>) or package(=<crate>)'

Each test runs in its own process, as in CI, with the ignored tests included. `--workspace` builds the binaries that
tests start from other crates. The round limits its tests to the touched crates because CI runs the full suite; CI also
runs the tests that the `improve-round` profile drops (`rust/.config/nextest.toml`), and its `cargo test --doc` step
covers doc tests, which nextest does not run. The round's profile home
(`~/improve/home`) leaves `remote_run.hosts` unset by design: finding it unset is expected, and the checks run
directly in the clone, reaching no other host — the round uses neither the remote-run runner (`dev/remote-run/`) nor
an ssh connection. The helper runs the builds with four build jobs at nice level 19, so the host's CPU stays with the
other owners' builds. A test that fails inside the write boundary because the boundary refuses a path is reported
as not run, with the refused path named; main's CI run decides for that test, and the round reports it
neither as passed nor as a round defect.

When the topic changes a file that a page loads (a style sheet, script or template under `web/`), run every browser
test, that is every `web/tests/` file that uses `lib/browser_driver`, from the clone's root on the round host before
Step 5:

    node --test --test-concurrency=4 $(grep -l lib/browser_driver web/tests/*.test.{js,mjs})

It needs no `node_modules`: the tests start the round's browser, and the write boundary allows the run. Run the files
that fail again on `origin/main`. A failure that the topic causes is settled in the same topic, by a fix or by a test
update that the evidence names; a failure that `origin/main` has too is reported and does not hold the round.
The rule holds for each head that the round is about to merge: when a commit after the last run of the command changes
such a file, or the round adopts a pull request that changes one, or a Step 8 repair changes one, run the command on the
new head before the merge.

## Step 5: write the evidence and open the pull request

The pull request's evidence carries numbers, commands and conclusions. Keep every screenshot, measurement log and
other evidence file in the round's evidence directory,
`~/improve/<direction>/evidence/<UTC round start, YYYYMMDDTHHMMSSZ>/`, one directory per round; the clone holds code
only. Before a serve trial side runs, export `CHARLIEBOT_RELEASE_RUN_DIR` at that directory — without it the trial
writes `$CHARLIEBOT_HOME/logs/release`, which the write boundary refuses. The round's runner sets
`CHARLIEBOT_TRIAL_PROBE_ANSWER` to the launch's probe answer, so the trial takes its probe model from that file
rather than resolving `backends.calls.probe`, which only a server does.

The pull request names each screenshot by file name and width, at the widths and states the Web UI Changes rule in
`AGENTS.md` sets, and names no link to an evidence file and no host path. A pull request that cites a timing or
memory figure names each record that produced it: a side record on its own line starting `Side record:` and ending
with the record's file name; or, for a poor-network bench figure — one run directory that `dev/poor-network/run.sh`
writes — one line per side starting `Poor-network run:` and carrying the run id, the side and the full commit sha
that side measured, with the run's result files under the evidence directory's `extra/poor-network-rows/<run id>/`.
`pr-create` and `pr-merge` refuse a citation outside these
forms, and the merge gate refuses a `Poor-network run:` line whose result files are absent or record a different
commit. The sentence that states a figure names the side that produced it. Each cited side record is complete, and
its raw output location holds the side's output; a first-screen side that exits 1 is complete when its output holds
the judge's verdict for each window size, and its timeline is `first-screen-timeline.json` in its output directory. A
pull request that cites such a record lists each side's findings in its body, and the review judges whether the after
side is free of the findings the fix targets. A ready pull request names at least one side record when the evidence
directory holds side records. Step 9 carries the evidence files to the user.

Push the branch and open one pull request against `main` through the posting script:

    $IMPROVE_KIT_DIR/dev/improve/github-post.sh push origin improve/<direction>/<topic slug>
    $IMPROVE_KIT_DIR/dev/improve/github-post.sh pr-create --title "<topic>" --body-file <body file> --evidence-dir <the round's evidence directory> --base main --head improve/<direction>/<topic slug>

When the body names pending measurements, add `--draft` (category rule). The body carries the direction's evidence
under a `## Evidence` heading; the `contract-check` job of `pr-body.yml` rejects a pull request without it. One pull
request per round is the unit that CI and the reviewer check.

## Step 6: make the head current, then review the diff

The freshness step decides whether the head needs a rebase onto the latest `origin/main`, and the round runs it
before every review, so each verdict reads the head that merges. `dev/improve/freshness-check.sh` on the current
head reads `origin/main` into a ref of its own process: exit 0 means the rebase may be skipped, exit 1 means a
rebase is required — rebase onto the latest `origin/main` and push the rebased head through the posting script with
`--force-with-lease` when the rebase moves the head; a conflict the round cannot resolve abandons the pull request
as Step 7 describes — and exit 2 means the check could not decide: stop and report the cause it names on stderr,
never skip the rebase silently. The rebase, or the clean check, proves the topic still applies to today's `main`.

Then wait for the checks of the head with this call, repeated while it exits 8 (a check is pending) or prints
`no checks reported` (the push has registered none yet):

    sleep 60; gh pr checks <n> --repo "$IMPROVE_REPOSITORY"

In its result, a red check whose failure the newest concluded main commit also has is inherited and does not hold the
merge (when that commit lacks the failure and the head's newer base has pending runs, wait for the base — a failure
the base's completed run then has is inherited the same way); a red
check the base does not share takes the fix steps of Step 7 and the fixed head runs the freshness step again; a check
that a newer head or a merge cancelled is superseded, not red; a check whose newest run is cancelled or skipped with
no newer run holds no verdict — rerun it and wait again. With the checks green or inherited, confirm the pull
request still carries a diff against `origin/main`; an empty diff means the topic already landed — close the pull
request as a duplicate through the posting script with `improve-abandoned: <topic> — duplicate of #<N>`.

The review is an independent check that the topic is complete and correct, run on the backend that
`backends.calls.improve_review` selects; the round names no model, option or agent CLI for it, and the review's
credential reaches only the review process.
`$IMPROVE_KIT_DIR/dev/improve/review-run.sh` is the only way a round starts a review; its header states its
arguments. `start` itself refuses a head that needs a rebase or adds a too-wide comment line, and a head its checks
cannot decide on. A refusal uses up no review: repair the head as its message says, send it through this step and
call `start` again. `start` builds the review input through `review-task.sh` — the review prompt, the round's settled
items, and one line per image that the pull request body of the reviewed head names — and starts the review as a round job, so it runs in the round cgroup and outlives the call; `wait` returns
within one tool call's limit: exit 0 when the review wrote a verdict and exited 0, exit 1 when it ended with no
verdict or a non-zero status (or its job ended with no `review.status`), exit 3 while it still runs.

The line's dispatch note may hold one section headed `### Settled items`, which the launcher sends with the launch
and `review-task.sh` gives every review verbatim; the review treats each item as a decision, not a finding. A note
with two such sections or one with no item stops the launch with exit 1. The round passes its evidence directory to
the launcher for every review, whatever the direction, so the review reads the screenshots the body names. The
review's working directory is a scratch directory the round makes with `mktemp -d` under its TMPDIR, outside the
clone and not a git checkout; the review's write boundary allows the scratch directory, the session directory and
the evidence directory, and denies every other write.

When each review ends, the launcher records it in the evidence directory under the review's order `<n>`, counted
from 1: `review-<n>-verdict.txt` holds the verdict text, `review-<n>-events.ndjson` a copy of the event stream, and
`review-<n>.status` four lines — `review=<n>`, `head=<sha>` (the head the review read), `exit_status=<n>`,
`cause=<one line>`; a review whose
job ends before it writes `review.status` leaves `review-<n>-ended.txt` instead, and `review-<n>-review.log` keeps
its log. `review.status` and `review-events.ndjson` are the readers' copies of the round's last review, so they
never show an earlier review. Each review's scratch directory stays until the next round's start. A failed review's
record is quoted and its scratch directory named in the round's final message.

The round posts each verdict as one pull-request comment through the posting script:
`github-post.sh pr-comment --body-file <review file> --verdict-head <sha> <PR>`. The file is the verdict text plus
one final line `Round start: <the round's start stamp>`; `--verdict-head` names the full head sha the review read,
and the script refuses a head that is not the pull request's current full head sha. That comment is the verdict comment:
it carries the verdict without the event stream, and `pr-merge` reads its head sha. A verdict is clean when it
reports no issues; otherwise it reports findings.

A verdict with findings is acted on: the round fixes every finding on the same branch, pushes the fix, runs the
freshness step on the fixed head and reruns this same review once on that head — a round runs at most two reviews.
A review that the launcher repeats by itself, because a renewal of its login cut it off, keeps its order and does
not count against the two.
When the rerun reports findings, the round leaves the pull request open: its verdict comment names the head and the
open findings, and Step 2 adopts the pull request in the next round. A review that cannot run or fails leaves the
pull request open too, and the round reports the reason in its final message. A head
change after the verdict makes it stale — a review fix, a rebase, an update from main, a CI fix or any other push, a
pure update from main included — and the new head goes through this step, counting against the two reviews; when
the round has no review left it leaves the pull request open for the next round. Every wait of a round stays inside
the round's run until the verdict is posted and the merge or no-PR outcome is reached; the round has no wake, and a
silent skip breaks the protocol.

## Step 7: land the pull request or abandon it

Merge only when the merge head carries a clean verdict and the pull request is ready for review. A round merges its
pull request inside the round unless its direction's setting turns round merges off — `ENABLE_ROUND_MERGE`, which
`round-merge-off.txt` sets per direction; when off, the round merges its pull request by no other call: `pr-merge`
refuses the merge inside the round and the round ends with its pull request open, and a merge outside a round lands
it through `dev/improve/merge-outside-round-fresh.sh`. Every merge head has passed the freshness step, its
review and the browser tests that Step 4 requires. When the newest verdict comment has no `Round start:` line, or that
directory is missing, or the body names a screenshot file and the record is missing, the merge needs a new review: the
round reviews the head again before the merge. A merge outside a round needs the same new review when that directory
lacks one of the four facts — the entry point names the missing file and sends nothing — and leaves the pull request
open for the next round's adoption. When the
pull request is a draft, leave it open for its runner and end the round after its verdict.

Before the merge, the pull request's title and body describe its final commits; when the branch gained commits after
the description was written, update them through `github-post.sh pr-edit <PR>`, keeping the body's `## Evidence`
section. Read GitHub's `mergeable` state, reading it again while GitHub has not computed it:

- Mergeable: merge the reviewed head without a rebase through `pr-merge`, unless exit 77 refuses it.
- Conflict with `main`: rebase onto the latest `origin/main`, resolve each conflict and push the resolved head
  through the posting script with `--force-with-lease`; the resolved head is a head change and goes through Step 6,
  its review counting against the two. A conflict that cannot be resolved abandons the pull request: write
  `improve-abandoned: <topic> — conflict with origin/main` into a comment file and close it through
  `pr-close --comment-file <file> <PR>`; the abort restores the branch, leaving the clone clean.

Every `improve-abandoned:` and `improve-waiting:` comment goes through the posting script; the comment records the
topic for the next round.

The merge names the evidence directory of the round whose newest verdict names the merge head — this round's, or for
an adopted pull request or a merge after the round ends, the directory that the newest verdict comment's
`Round start:` line names, `~/improve/<direction>/evidence/<Round start>/`. The round keeps four facts in that
directory — `inflight-files.txt` (the in-flight list the round read; no merge's claim check reads it, though a merge
still needs the file present), `round-events.ndjson` (the round's event log at its end), `kit-revision` (which names
its skills) and `repository` (the round's `HOST/OWNER/REPO`) — which the runner copies at the round's cleanup before
it removes the launch directory; a merge outside a round checks its claims against an in-flight list built at merge
time and its round skill reads against the skills tree of the evidence's kit revision.

Every `pr-merge`, inside a round or outside, names that directory with `--evidence-dir`, and a body that names a
screenshot also passes `--review-record <that directory>/review-events.ndjson`; the check reads the record in the
review backend's format from `<that directory>/review/option.json`, with a Codex review's rollout under
`<that directory>/review-codex`.

Outside a round, every merge goes through
`dev/improve/merge-outside-round-fresh.sh --evidence-dir <dir> [--review-record <file>] <PR>`, every pr-create through
`dev/improve/create-outside-round-fresh.sh --evidence-dir <dir> --body-file <file> pr-create ...`, and every other
github-post.sh verb through `dev/improve/github-post-outside-round.sh <verb> ...`. The two `-fresh` entries run on the
host that holds the task worktrees and take absolute paths on the round host: they build the claim directory at call
time with `dev/improve/fresh-claims.sh` and send the call to the round host, whose kit of this checkout's revision
runs the checks and reads the evidence directory there (a checkout whose `dev/improve` differs from HEAD refuses).
`github-post-outside-round.sh` runs on the round host under the live revision the runner's `bin/charliebot` link
names, and resolves a relative `--evidence-dir` against the current directory; its pr-comment, pr-close and pr-edit
name their repository with `--repo <host/owner/repo>`, and push needs neither `--evidence-dir` nor `--repo`. Each
entry checks the items its call needs first — the round profile home and its leak patterns file among them — and a
missing item stops it with a named refusal; a round host with no kit for the revision refuses before any GitHub call
and names it. A merge outside a round also checks the round's skill reads against the skills tree of the evidence's
kit revision; a revision whose tree the round host's runner checkout lacks stops the merge and names it.

pr-merge's readback and exits: after the merge attempt or the queue bound it reports the state and head GitHub reads
back — `MERGED` names the reviewed head and merge commit, `OPEN` names the current head and reason, an unreadable
readback names its failure and leaves the merge unconfirmed; exit 0 means merged at the reviewed head; exit 1 means
nothing merged (GitHub refused, the head moved while it waited, or a check fails in a way main lacks or does not
settle within the bound — the output names each failure with its run link); exit 4 means GitHub does not confirm a
merge at the reviewed head; exit 2 means the main-movement check could not run. A round report names a merged head
only when GitHub reads `MERGED` at that head.

Every merge holds the landing queue's turn; the merge waits for the head's checks before it enters the queue, a
merge whose head passes a check the newest concluded main commit fails takes the front of the queue behind its
holder, and any other entry is ordered by the CI-pass time of its head. Inside a round the wait runs in a holder job
the round's cgroup keeps alive past the call, and the call waits at most 780 seconds: exit 76 means the holder
still waits (nothing merged, the entry stays queued, and the round reruns the same pr-merge, which resumes the wait
with no second review of an unchanged head); exit 75 means the queue's four-hour bound was reached (the entry was
removed, no merge was sent); exit 77 means origin/main holds a commit the reviewed head lacks that changes a file
the pull request
changes (nothing merged even when GitHub reads mergeable — `dev/improve/main-movement.sh`): the round rebases onto
the latest `origin/main` and reviews the rebased head (Step 6), that review counting against the two. After exit 77 a
merge outside a round leaves the pull request open, and Step 2 of the next round adopts it. Outside a
round the call itself waits at most 780 seconds and exit 75 at that bound removes the entry, and the caller reruns
the merge; a check still unsettled at the bound, or one whose result cannot be read, makes pr-merge exit 1 and name
the check, and nothing queues. Every
merge pins GitHub's merge to the reviewed head (`--match-head-commit`), so a push during the wait cannot merge
unreviewed code; a head move during the wait ends it — the entry is released, nothing merges, pr-merge exits 1 — and
a head read that fails does not end it. When GitHub reads `OPEN` at the reviewed head, an adoption round retries the
merge.

A red check is read with `gh run view <run-id> --repo "$IMPROVE_REPOSITORY" --log-failed`. A failure inside this
diff earns at most two fixes on the same branch: each fix pulls the branch with `git pull --ff-only origin <branch>`, fixes, pushes
through the posting script and watches the checks again, and the fixed head goes through Step 6; when the check
stays red after the second fix, abandon with `improve-abandoned: <topic> — <reason>` through `pr-close`. A failure
outside this diff takes the outside-diff steps: update the branch from `main` through the REST endpoint
(`gh api --hostname "${IMPROVE_REPOSITORY%%/*}" -X PUT "repos/${IMPROVE_REPOSITORY#*/}/pulls/<PR>/update-branch"` —
gh 2.45 has no `pr update-branch`), and when the endpoint reports no update needed, rerun the failed jobs with
`gh run rerun <run-id> --repo "$IMPROVE_REPOSITORY" --failed`; when the checks pass, send the head through Step 6
when it has no clean verdict and to the merge when it has one; when the check is red again, read main's CI state
(Step 8); when main failed, repair it first and restart from the branch update when the repair merges; when the
repair returns with main still failed, leave the pull request open with `improve-waiting: main fails <check> at <sha>` — the
failing main run's id goes in the round report and the line note, not the comment — and end the round; when the
main run passed, the failure comes from this diff and the inside-diff steps apply.

## Step 8: repair main first when main is red

Main's CI state is the newest run of `ci.yml` on `main`. When it is in progress, wait for it as Rules every round
keeps states — the round's guard refuses `gh run watch` and `gh pr checks --watch`, which wait past that limit and
spend the shared REST quota. When it failed, repair `main` before the round continues: a red main
turns every direction's checks red.

The repair branch is the fixed name `main-repair/current`, shared by all five directions, one repair at a time; the
merge deletes it and an abandoned repair closes with `--delete-branch`. Before building a fix, read the branch and
the open `main-repair/` pull requests: when the branch exists with an open pull request, a repair already holds it —
another direction's, or this direction's own left open under round merges off — so this round waits: write
`improve-waiting: main repair held by an open repair` on this round's pull request through the posting script and
end the round. When the branch exists with no open pull request, the round that pushed it died before opening one:
check out the branch, open its pull request through the posting script with the round's evidence directory, and
continue at the repair's diff confirmation; a "pull request already exists" refusal means another direction opened it
first — wait as above.

When the branch is absent, this round repairs `main`: read the failure with
`gh run view <run-id> --repo "$IMPROVE_REPOSITORY" --log-failed`; when the run's `attempt` is 1, rerun the failed
jobs once and watch — a green rerun returns to the sending step; when the failure names its fix, create
`main-repair/current` from the failing main sha, apply the fix, commit and push without force
(`github-post.sh push origin HEAD:refs/heads/main-repair/current`; a rejected push means another direction's
repair went first — wait as above; a failing test without its expected value in the log names no fix, because a
guessed value would hide the regression);
open the pull request through the posting script with `--head main-repair/current`; a red check follows the
inside-diff fix steps with the same two-fix budget; confirm the repair still carries a diff against a fresh
`origin/main` — an emptied repair has nothing to merge, so close it with `--delete-branch` and the comment
`improve-abandoned: main repair — nothing left to merge`, then return to the sending step; review the repair with
Step 6 and act on its findings — a repair lands on `main` as well, so it gets the same review, and under round
merges off the round leaves it open and returns with main still failed; a green repair merges as Step 7 states,
then the round waits for the merge's main run and returns to the sending step. When the failure names no fix, or
the repair pull request is abandoned, return to the sending step with main still failed.

When the newest comment of an adopted pull request starts `improve-waiting:`, read main's CI state first: repair
main when it failed; when the repair returns with main still failed, end the round with no change; when the main run
passed, start the outside-diff steps from the branch update.

## Step 9: report once at the end

Before the round ends, write the round's final report to `report.md` in its evidence directory — the round ends when
that file exists, a turn that ends without it is resumed (up to three continuations), and the report carries the
same content as the final message so it survives a lost final message. The evidence directory stays after the round.

Write one final message naming: the topic; each dropped claim from
`"$IMPROVE_LAUNCH_DIR/inflight-files-notices.txt"` (a worktree with its newest time, or a branch with its merged
pull request and merge time); each claim the claim check passed, with its branch, and each passed
absent-on-origin-main claim; the kit revision from `IMPROVE_KIT_REVISION`; the pull-request link; the merge state
from pr-merge's readback (MERGED with the merge commit, OPEN with the reason, or unconfirmed when the readback
failed — a report names a merged head only for a pull request that reads `MERGED` at that head); each run id the
round read; the evidence summary; for a pull request that names screenshots, each named screenshot and whether the
review read it; and the absolute path of the round's evidence directory on the remote host. It names no file-server
URL. The message wakes the task session, which replies to the user with file-server links minted from the copy the
launcher places at `~/improve/<direction>/evidence/<round>/` on the task host; no evidence link appears on GitHub.
When the round opened no pull request, it gives the reason; a round that cannot finish its wait leaves its pull
request open and reports that — Step 2 adopts it in the next round.
