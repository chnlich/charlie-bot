# Improve round: landing protocol

This file is the round protocol for the five improve directions.
Each direction prompt names its own scope, topic sources and evidence.
This file carries the steps that every direction shares.

Every direction except `code_style` reads `skills/writing-style/genres/code.md` before writing code; its rules govern
those diffs.
The `code_style` direction takes its rules from the pinned Google guide named in `code_style.md`.

`main` takes no direct pushes: every change lands through a pull request.
The pull request is the triage record, and CI is the full test run.

Category rule: a pull request whose body names pending measurements is a draft.
Its runner marks it ready for review once its body records the results.
A round adopts only a pull request that is ready for review.
A round merges only a pull request that is ready for review.
A draft is left to its runner, and a round does not count a draft as the started topic.
When a round opens a pull request whose body names pending measurements, the pull request opens as a draft.

Category rule: a background job that must outlive the shell call that starts it — a side, a measurement driver, a build — starts through `$IMPROVE_KIT_DIR/dev/improve/round-job.sh <command> [args...]`.
The entry moves itself into the round cgroup that `CHARLIEBOT_SESSION_CGROUP` names before it runs the command, so the job and every process it starts sit outside the call cgroup whose guard ends the call's processes at the call deadline.
The command runs in a session of its own (setsid), so the process-group kill that Codex sends a shell call about 0.1 s after the call returns does not reach it.
The round's end ends every process the round cgroup still holds, so a job started this way never outlives its round.
An unset, empty, missing or unwritable round cgroup refuses the job by name and starts nothing: the entry never runs a job in the call cgroup.
A caller that is not a process-group leader keeps the job's pid, because setsid execs in place. A caller that leads its process group gets setsid's pid, which waits for the job and returns its exit status; a signal to that pid ends only the wait and leaves the job running.

Every text the round writes to GitHub — a pull-request title, body, comment, commit message or branch name — goes through `$IMPROVE_KIT_DIR/dev/improve/github-post.sh`, which checks it against the leak rules and the round's credential values before it sends anything.
Run ids, and the other identifiers that the leak check refuses, stay out of every pull-request title, body and comment.
Each run id the round reads goes in the round report (Step 9) and the line note instead.
Every push and every `gh` call of the round passes the same credential check: the clone's pre-push hook checks each pushed commit's message and diff, and the round's `gh` checks every argument and file argument.
A credential value never enters any text the round writes, and no write reaches GitHub while the check holds a hit.
A leak-rule hit is the only hit the round rewrites: the round removes the matched content from the text, rewrites it, and runs the subcommand again.
The script sends nothing on a hit, so the posted text is always text that passed.
A credential hit stops the round. The kind that the check names is the round's stop reason, and the round writes no rewrite of the text.
Inside a round, a merge goes through the posting script's `pr-merge` unless the round's direction turns round merges off (Step 7).
`pr-merge` refuses a merge whose head lacks a clean verdict,
refuses a head with a failed check that the newest concluded main commit lacks,
and names each failure with its run link,
refuses a diff whose claim on a listed path the round's change newly conflicts with, as Step 3's merge test states,
refuses a web page change whose evidence directory fails the screenshot check, whose pull request body names no
`View:` line, or whose review record shows no read of a screenshot that the body names, and carries the `View:` lines
into the squash commit message. Each `View:` line follows the View contract that `charliebot land --help` states.
Calls that carry no round-written text stay bare `gh` calls: the `gh` on the round's PATH is the shim that `remote-runner.sh` installs from `gh-shim.sh`, and it checks their arguments. This includes:

- `gh api --hostname "${IMPROVE_REPOSITORY%%/*}" -X PUT "repos/${IMPROVE_REPOSITORY#*/}/pulls/<PR>/update-branch"`;
- `gh run rerun <run-id> --repo "$IMPROVE_REPOSITORY" --failed`;
- the read-only calls.

Every `gh` call of the round names the round's repository, `$IMPROVE_REPOSITORY` (`HOST/OWNER/REPO`), which the runner exports from the launch's `repository` fact: `gh` takes it with `--repo`, and `gh api` takes its host and its `OWNER/REPO` from it. No call reads the repository from its working directory.

## The round's state sources

A round runs on the improve host, which has no CharlieBot server.
Its state sources are these:

- the launch directory, `$IMPROVE_LAUNCH_DIR`;
- the direction prompt, `$IMPROVE_KIT_DIR/dev/improve/<direction>.md`;
- the evidence directories under `~/improve/<direction>/evidence/`;
- git, in the direction's clone and at `origin`.

A `charliebot` command that needs the server exits non-zero in the round.
When the round's own scan or measurement cannot run, the round stops and names the missing input.
The round does not reuse an earlier round's result as its current state.

## Rust production scans

A round's scan of Rust production code goes through `$IMPROVE_KIT_DIR/dev/improve/rust-production-scan.mjs`.
The tool yields the production lines of the Rust files or directories that the scan names, each with its file and line,
and it leaves out the test items and the files under `tests/` directories. It reads only the `.rs` files that git
tracks, so ignored build output under `target/` and untracked files stay out.
With `--test`, it yields the test lines instead, the lines it leaves out, in the same form.
It fails with the file and line on input it cannot parse, so an empty result means that no production line matched.
A round's report names the tool's revision for each scan it cites; the tool's stderr summary line carries that revision.

## The round's browser

The runner resolves the round's browser before the round starts: the Chrome of the Playwright build that
`dev/improve/side-env.sh` pins (`SIDE_ENV_BROWSER_BUILD`) under the runner's own home. It starts that Chrome once
under the write boundary. A browser that does not start ends the launch with exit 7, and stderr names its path and the
error.
The round environment names that browser in each of these variables:

- `IMPROVE_BROWSER`, for a round-written driver and the kit's screenshot driver;
- `LIVE_SHOT_CHROME`, which `scripts/live-shot.mjs` reads before its own lookup;
- `POOR_NETWORK_CHROME`, which `dev/poor-network/run.sh` reads before its own lookup;
- `CHARLIEBOT_TEST_CHROME_BIN`, which the Rust artifact check test and the `web/tests` browser integration tests read;
- `CHROME_BIN`, which `scripts/sidebar-search/measure_common.js` reads as its launch `executablePath`;
- `README_CAPTURE_CHROME`, which `dev/readme-screenshots/capture.sh` reads before its own lookup.

A round's browser tools and the repository's browser tests start the browser these variables name. A round-written
Playwright driver passes `$IMPROVE_BROWSER` as the `executablePath` launch option. Outside a round, each tool keeps its
own lookup, except a side that `dev/improve/side-outside-round.sh` runs, which takes the round's browser.
A round takes no browser from `PATH`, because the system chromium there is a snap wrapper that cannot start under the
write boundary. No round changes `HOME` to find a browser.

## Web page evidence

A round takes the screenshots of a web page change from serve trials of its before and after trees on the shared mock
home, at the widths in `dev/window-sizes.json`, each under the input profile that
`dev/improve/ux-input-profile.mjs` gives its width. A web page change runs without a CharlieBot server on the round's
host: each serve trial runs its own server, and the screenshot check and the merge check read none.

The side's command runs under its trial. A side whose screenshots are only views at load uses the kit's screenshot
driver, `dev/improve/shoot-side.sh`, as that command. A side that also runs clicks, or captures a state that a click
reaches, writes its own driver. That driver calls the kit's screenshot driver for the view screenshots and follows the
Input profile rule below.

### The View session

A `/?session=<id>` View line opens on the live server after the release switch, so its session must be one that the
live server knows, unless the line carries the `View (not-found):` marker that `charliebot land --help` defines; a marked line's session must be one that the live server does not know. The launcher
reads the live server's task tree, including archived rows, when the round launches and writes the sessions the tree
lists to `live-sessions.tsv` in the round's launch directory. The tree lists the sessions that `charliebot land`
resolves for a View line, so the record and the live server judge "known" alike (dev/improve/live-sessions.sh). The runner keeps a copy
beside the other merge facts in the round's evidence directory. That record is the source of each View session that
the round names as known: a round picks a session with long real content from it, by the session's name, and names the
session's id in the View line. A marked line names an id that the record does not list. A web page PR whose View line
does not judge as its marker says against the record is refused at `pr-create` and at `pr-merge`, and so is a web page
PR that names a session when the record is missing. A View line that names no session is not checked against the record.
The round's View checks judge each session by the record: the live-sessions record check above, and the screenshot check
that `pr-create` and `pr-merge` run with `--live-sessions`. The round host has no server, so neither check asks the live
server. A refusal by either check refuses the pull request or the merge, and nothing is sent or merged. The record is
read at launch, so a session that the live server creates or removes after the launch is judged as the launch read it.

### The shared mock home

The runner supplies the complete shared mock home before the round, at `~/improve/mock-home/<DATA_VERSION>/`.
The round names the DATA_VERSION of that home. The round's environment sets `IMPROVE_MOCK_HOME` to that directory
(`side_env_export_mock_home` in `dev/improve/side-env.sh`), so every side and chain of the round reads the same home.
A serve side that runs with `IMPROVE_MOCK_HOME` set passes it as `--seed-home "$IMPROVE_MOCK_HOME"`, and
`dev/improve/trial-side.sh` exits 2 on a serve call that leaves `--seed-home` out.

A chain of sides starts with `dev/improve/chain-preflight.sh <VARIABLE>...`, which names every variable that the chain's
sides read. It exits 2 and names the first one that is unset or empty, before its first side starts.
Both sides seed their trial from this home, and the round does not change it, so the before and after views compare.
The home has the production number of sessions, so the pages show representative content and layout.
The home binds scheduled tasks to some of its manager sessions, so a served round shows cron-bound session pages and
their Task & context dialogs.
Its sessions are task-tree nodes with a boot marker, so a serve trial's start logs no node failure.
Each default cron task that the trial seeds is bound to one of the home's sessions before the trial's server starts, so
a served round's task tree holds exactly the home's sessions. The sidebar lists only some roots of that tree.
Each side's server passes `mock-home check` before that side takes any screenshot or measurement. Exit 1 means the
server reads data outside the shared mock home, and it stops the round before any measurement.

### The serve trial

Each side is one serve trial, run through `dev/improve/trial-side.sh`. Its arguments take the form
`--serve --seed-home <the shared mock home> <commit> <server binary> -- <driver command>`. The side runs the kit's
`scripts/release/trial.sh` on the served checkout, so no caller names a trial.sh. Outside a round,
`dev/improve/side-outside-round.sh` runs one side with the round's side environment, and before it takes the bench
lock or starts a trial, it checks the inputs, the round host, the round's tools, the browser and the probe answer; a
failed check exits 2 and starts nothing.

A serve-trial side whose driver is the page-load/perf measurement (`dev/improve/page-load/perf-side.sh`), whether a
round runs it or `dev/improve/side-outside-round.sh --side page-load` does, reads the improve host's five-minute load
average, the second field of the local `/proc/loadavg`, before it takes the bench lock, writes its side record or
starts any trial, server or browser work. At 10.00 or higher the side exits 10 and starts nothing: stderr carries
`capacity-skip`, the host's hostname, the measured load5, the fixed threshold 10 and that the measurement side was
not started. That is the same host-capacity skip the launch reports with its exit 10, not a defect in the side's
content; a later attempt runs the side once the host's load falls below the threshold. A load that cannot be read or
parsed exits 3 as a preflight failure. The threshold is the launch gate's fixed 10 for every direction and member; no
setting names it. Below 10 the side proceeds unchanged, and a serve side that is no perf measurement never reads the
load.

The before and after servers use the same release profile on the same host. One release binary built from `origin/main`
serves both sides only for a web-page change whose diff touches no file that the server binary embeds at build time: the
binary then serves the `origin/main` tree and the branch tree alike, so the change under test is the only difference
between the sides. Any other change runs the after side on a binary built from the branch, and the before side runs
`origin/main`. The intended change is the only source difference between the sides.

The embedded set is read from the source by `dev/improve/embedded-files.mjs`, from the commits' own objects. It holds
the web files that `rust/crates/app/server/src/inline_js/names.rs` lists, each resolved as `build.rs` of
`charliebot-server` resolves it, and the files that production Rust code includes with `include_str!`,
`include_bytes!` or `include!` (`dev/improve/rust-production-scan.mjs` leaves the test code out). A web file that the
page reads at run time is not in the set, so the side serves it from its own tree.

Each serve binary records the commit it was built from in `<binary>.source-commit`. Build it with
`$IMPROVE_KIT_DIR/dev/improve/side-build.sh build <commit> <dir>`, from the round clone checked out at that commit with
no tracked changes. `dev/improve/trial-side.sh` refuses a serve side whose binary was built from another commit when the
diff between the two touches a file in the set, before the side takes any screenshot. The refusal names the files and
the remedy, and it also refuses a binary with no record.

The trial exports `CHARLIEBOT_SERVE_URL`, `CHARLIEBOT_SERVE_AUTH_HEADER` and `CHARLIEBOT_SERVE_PID` to the driver. The
driver makes every request and process read through that trial's server.

The driver writes each screenshot into the round's evidence directory (Step 5). Its other raw output goes to
`IMPROVE_SIDE_OUTPUT`, and the side record stays in the round's evidence directory.

Before a served-byte comparison, both captured byte sets pass through `dev/improve/served-bytes-mask.sh`. The filter
masks only the values that name the side's build or run tree and changes no other byte. Every other byte difference
stops the round, unless the lead has approved a narrower field-specific mask with its proof.

### A side past one tool call

A side can outlast one foreground tool call, which ends at 15 minutes. Start the side through the round-job entry, keep
its pid, and wait for it in calls that each end before the limit:

    dev/improve/round-job.sh dev/improve/trial-side.sh --serve --seed-home "$IMPROVE_MOCK_HOME" <commit> <server binary> \
      -- <driver command> >"$side_out" 2>&1 &
    echo "$!" >"$side_pid"

    timeout 780 bash -c 'while kill -0 "$(cat "$1")" 2>/dev/null; do sleep 5; done' _ "$side_pid"

A wait that ends first leaves the side running, and the next call waits again. The side's exit status is in its side
record, and its stderr is in `$side_out`.

To stop a side, send SIGTERM to its pid. A side started in the background by a non-interactive shell ignores SIGINT,
so send TERM. The side forwards the signal to its trial, waits up to `IMPROVE_TRIAL_STOP_WAIT_SECONDS` (120 by default)
for the trial's processes to end, releases the lock, records `exit_status=143` and exits 143. The trial's cleanup runs
to its end and removes the trial tree, so the next side for the same commit starts. When the trial needed a SIGKILL at the
bound, the side stops the trial's serve unit and removes the trial's tree and temp root, and the stop line says `removed`.
A path that stays is named on the stop line with its reason. `scripts/release/trial.sh` then refuses every later side
for that commit until that path is gone, so the round reports the refusal and the path.

A `timeout` around the side stops its trial the same way: the signal that timeout sends reaches the side, and the side
stops the trial and exits after the trial has ended. A foreground `timeout N trial-side.sh ...` therefore ends after N
plus up to the stop bound, so N must leave room for it; a side that can run past one call uses the background form.
A SIGKILL cannot be caught: a side that receives one leaves its trial running, so no caller sends KILL to a side.

### The lock of a side

Only an improve-ux side runs beside the bench lock. Each screenshot and click side of a ux round runs with
`IMPROVE_TRIAL_USE_LOCK=0`, and `dev/improve/trial-side.sh` refuses that value for every other direction and for
`dev/improve/first-screen-side.sh`. The first-screen side keeps the default of `IMPROVE_TRIAL_USE_LOCK` and holds the
lock, because its timeline reports milliseconds. Screenshots and clicks do not depend on a quiet host, and the bench's
scopes keep CPU priority over the improve scopes, so the side does not take the bench's CPU.
The side's evidence records the bench-lock holder (the process that holds the lock, or `none`) at the side's start and
at its end. A holder that the side cannot read is recorded as unreadable, with the reader's reason, and the side runs
anyway: a side beside the bench lock never waits for it and never refuses to start because of its holder.

Every other direction's screenshot side holds the bench lock from trial startup through its screenshots, its clicks and
trial shutdown. It keeps the default of `IMPROVE_TRIAL_USE_LOCK`. A side that reports any timing or byte-over-time
measurement holds the lock the same way, because a timing taken beside a bench measures that bench's CPU contention.

A side that holds the bench lock waits at most the lock's wait limit, 15 minutes in a round. If the wait expires, that
side takes no screenshot or measurement. The round reports no result from an incomplete pair, stops without opening a
pull request, and names the held bench lock in its stop reason. The round reports the stop, and a later fire takes the
topic again.

Two waits in the kit end with exit 75, and no caller reads one for the other. The bench-lock wait leaves no side record
and no pull request. The landing-queue bound sends no merge, and pr-merge reports the pull request state that GitHub
reads back (Step 7).

### Input profile, clicks and writes

Every capture and click runs under the input profile of its window size, which `dev/improve/ux-input-profile.mjs` gives:
a desktop size reports a fine pointer that hovers, and a touch size reports touch with no hover. A driver starts its
browser with `INPUT_BROWSER_ARGS` from that module, and it checks each size's profile on the loaded page before its
first capture at that size. A page whose hover and pointer answers differ from the profile is not captured. The kit's
screenshot driver makes this check for every view it captures. Before each capture, a driver calls `freezePage(send)`
from `dev/improve/ux-freeze.mjs` after that check, as the kit's screenshot driver does, so two captures of one commit
match. A driver that reuses one page for several sizes applies each size's profile on that page: `applyInputProfile`
reloads the page when a desktop size follows a touch size, so the check and the capture at that size run on the new
document, and the page state from earlier sizes is gone.

Every click a driver makes goes through the click helper, `dev/improve/ux-click-target.mjs` (`clickTarget`). The helper
resolves the control's selector at the moment of each click, so a click never lands on a position that an earlier load
or list recorded. The helper refuses a click in these cases:

- no box with a nonzero size appears within the wait that the driver states;
- the center of the box lies outside the viewport;
- another element covers the center of the box.

Each refusal names the selector and the reason, and a covering refusal also names the covering element. A refused click
is a driver result, and the evidence records it as one.

The round records each click's result in the evidence. A result names whether the click gives a visible effect on that
screen (a state change, a message or a navigation), and the non-GET requests and the WebSocket frames the click sends.
A control that the mock home cannot exercise, or that the screen shows as disabled, is recorded as not clicked, with its
reason.

The clicks run only against a serve trial on the shared mock home. Each write a click makes lands in that trial copy,
which has its own home, port and process tree, so the screen shows what it shows after a write there. Two rules decide
which writes start work, and each names what enforces it:

- A WebSocket write is dropped at send time when the driver installs the kit's frame guard
  (`dev/improve/live-read-guard.mjs`, `installWriteGuard`) before the page's first navigation. The kit does not launch
  the driver, so the install is the driver's duty. With the guard installed, every frame a page sends is dropped except a
  session socket's `subscribe` frame, so chat input and terminal input do not reach the server. Server frames and the
  page's handlers keep receiving, so the page's reads keep flowing. The guard records each dropped frame on the page
  (`globalThis.__uxWriteGuard.dropped`), and the click result names those frames.
- An HTTP write is one non-GET request. The driver intercepts each one a click issues and records it in the evidence.
  The kit does not check that intercept.

The kit does not keep a terminal socket from opening. A terminal connection starts a tmux session and a login shell in
the trial's own tmux server. The trial stops that server at teardown and fails the side when a process of its tree
remains. A seeded cron task is disabled and bound to a session of the home before the trial's server starts, and read
back as disabled after it. The scheduler binds nothing, so the mock-home check requires the served session list to equal
the manifest's.

A WebSocket is not answered with a stub, because a stub that stops the socket's reads freezes the page under test.

### Screenshots

For each width in `dev/window-sizes.json`, the driver takes a before and an after screenshot of each state
the change alters, and an after screenshot of each state the change adds. Each pair shows the same view before and after
the change, so the reader can see the user-facing difference. The driver starts the browser that `$IMPROVE_BROWSER`
names (The round's browser, above).

The kit's screenshot driver, `dev/improve/shoot-side.sh`, takes a view's screenshots at load: one per window size, each
under that size's input profile (Input profile, clicks and writes, above). Each side that takes a view at load runs it
for that view. The side supplies the view path and shared mock-home path; the serve trial supplies its URL and
authorization header. A state that a click reaches is captured by the round's own driver.

The evidence directory's top level holds only the screenshots the pull request body names: the before and after
screenshot of each view at each window size, each by its file name. Every other screenshot the driver takes — another
state, the screen after a click, a probe, or a crop at any other size — goes in the evidence directory's `extra/`
subfolder. The merge's screenshot check reads the top level only, and it refuses a PNG whose width and height are not
one of the window sizes that `charliebot screenshots sizes` prints, except each file that the body's `Demo:` line
names: an approved demo keeps the size it was rendered at, and the check requires only that it is a PNG at the top
level. `github-post.sh pr-create` holds the top level to exactly the files the body names before the review, and
`pr-merge` holds it again, so a stray shot at the top level or a named file the directory lacks stops the round there
instead of at the merge.

## The round's login and the launch's exit codes

The launch forwards the member's login for one round only.
A subscription member's access token travels to the host with the round, and its refresh token stays on the launching host.
The host keeps the token in the launch's `member-credential` file, mode 600, and the runner removes that file when the round ends.

- A Claude subscription round receives the token as `CLAUDE_CODE_OAUTH_TOKEN`.
- A codex round runs under `CODEX_HOME=/tmp/improve-<direction>/codex-home`, whose `auth.json` holds the access token and an empty `refresh_token`.
  The round uses that per-round login only inside its scope; the refresh token stays on the launching host. The runner
  removes `auth.json` when its round ends or a later start finds no live round. Symlink and ownership checks protect
  the directory and its parent before cleanup or use.
- A gateway member receives its token as `ANTHROPIC_AUTH_TOKEN`.
- A `cc-openai-compatible` member never reaches a round. The server refuses its option at save, at fire and at round start: its model is reached through the server's own proxy route, which a host cannot reach, and its Claude Code token is the server's access key.

The launch exits 8 before it contacts the host when the login's access token has less life left than `IMPROVE_TOKEN_MIN_SECONDS`, and its stderr names the login and the minutes left.
The launch exits 7 when a round dependency is missing, and its stderr names the missing item.
Neither exit starts a round.
An exit 8 moves the round to another pool member when the pool has one; an exit 7 does not, because another member would miss the same item.

Right after the host answers the preflight's ssh check, the launch reads the host's capacity in one ssh call: the five-minute load average, the second field of the host's `/proc/loadavg`, and MemAvailable, the second field of the `MemAvailable:` line of the host's `/proc/meminfo`, before it resolves the direction, builds the payload or starts the runner.
A read that fails or an answer that does not parse fails the preflight with exit 3, as an unanswered ssh call does.
At a load5 of 10.00 or higher, or a MemAvailable below the fixed floor of 25000 MiB — the round's 19G memory cap plus about 5 GB — the launch exits 10: no agent and no scope start, no input beyond the preflight's ssh answer and capacity read reaches the host, and stderr names the host, each measured value that crossed its bound and that the round was not started; when both bounds refuse, the one exit 10 names both measured values.
Exit 10 is a host-capacity skip, not a defect in the round's content: each bound is one fixed value for every direction and member, and a later launch runs the round once the host's load and memory recover.
Every process of a running round on the improve host runs at `oom_score_adj` 500: the scope's leader raises the value as the round starts and every process the round starts inherits it, the serve-trial scopes included, so a host-wide OOM kill ends the round before the account's service managers, which sit at 100. The heartbeat watch and the wrapper that ends the scope keep their own values, and a raise that fails keeps the round from starting.

## A dropped connection

The connection that carries a round can drop while the round runs.
The round runs on the improve host under its own scope, and a drop leaves that round as it was:

- A drop neither stops the round nor starts a second round of its direction.
- When the host answers again, the launch waits for the round's end, copies its evidence, and returns the round's exit status and final output.
- When the host stays unreachable past `IMPROVE_REATTACH_SECONDS` (1800 seconds by default), the launch exits 3.
- When the round's runner ends with no status, the launch exits 9.

Each failure message names the launch id.
The round's result stays on the host in `~/improve/results/<launch id>/`, as `status` and `output`.

## The member CLI version

A round runs the version of its member CLI that the server host runs, so any model that the server host's CLI serves also works on the improve host.
The launch reads that version from the agent binary's `--version` output: claude prints `X.Y.Z (Claude Code)` and codex prints `codex-cli X.Y.Z`.
The launch exits 7 before it contacts the host when that output names no version.

The runner installs that exact version from the vendor's distribution, and no other CLI on the improve host runs a round:

- Codex: the standalone package `codex-package-<arch>-unknown-linux-musl.tar.gz` of the GitHub release `rust-v<version>`. Its sha256 is the digest that the release's asset list publishes. The whole package is unpacked with its layout: `codex-code-mode-host` and `codex-exec-server` sit beside the executable in `bin/`, because codex starts them for tool calls. A codex install that copied only the executable failed every tool call on 2026-11-20 04:52 UTC.
- Claude Code: the native binary of the version's release, for `linux-arm64` or `linux-x64`. Its sha256 is the digest that the version's `manifest.json` publishes.

The install goes into `~/improve/runner/members/<kind>-<version>/` under the runner's build lock, before the write boundary starts.
The round's PATH puts that directory's `bin` first, so `claude` and `codex` never resolve to a copy in `~/.local/bin`.
The runner then checks the installed CLI's `--version` against the version the launch read.
When the install or the check fails, the runner exits 7 and its stderr names the local version and the host's version (`none` when nothing is installed). No round starts, and no other CLI is tried.

Retention bounds the disk: each kind keeps the version of its last round and every version that a live round names, and removes the rest when a round installs.
The round tools under `~/improve/runner/bin/` keep the current commit and the commits that live rounds name.

`remote-runner.sh --member-cli <kind> <version>` runs the same install alone, prints what the installed CLI reports and starts no round, so an operator can check a version before a round needs it.

These scripts run from the server's checkout at each launch, so a change reaches rounds on the remote test host when the server runs a release that carries it.

## Step 1: set the clone

The round runs on the remote host. Topic work uses the direction's clone,
`~/improve/<direction>/charlie-bot`; Step 6's reviewer uses a separate scratch clone.
This keeps this host's profile home and runtime clone out of reach.
The write boundary allows writes in that clone, in the evidence directory and in two scratch directories.
The scratch directories are `/tmp/improve-<direction>/` and the session TMPDIR, `/tmp/improve-<direction>-tmp/`.
Two rounds of one direction never run together: the runner's scope name, `improve-<direction>.scope`, refuses the second round.

The round start is the UTC stamp in `$IMPROVE_ROUND_START`, which the runner sets as the round's agent starts; Step 5 names the evidence directory with it.

The runner makes the round's `TMPDIR` as a new directory under the session TMPDIR, so the round's tool output has its own directory.
No round removes either scratch directory by name.
The runner owns `codex-home/` under `/tmp/improve-<direction>/`, and a round leaves it in place.
The session TMPDIR is empty when a round's agent starts: before the agent starts, the runner removes every entry that earlier rounds left in it, files included, and then makes the round's `TMPDIR` there.
The runner empties the session TMPDIR again when the round ends, once the round's processes and trial serve units are gone, so a round that ends leaves no trial tree behind. It keeps the entries when a process or serve unit of the round stays.
An entry that the round's end cannot remove is named in the round's `round-cleanup.txt`, which the evidence directory keeps.
A file that a later round needs belongs in the evidence directory, since the round's end and the next round's start remove the session TMPDIR's entries.
Each review's scratch directory sits under one of those `TMPDIR` directories.
The kept review record (Step 6) lives in the evidence directory, which this removal never touches.

The kit is the `dev/` and `scripts/release/` trees of the revision, plus `scripts/home-paths.sh`, which the `scripts/release/` trial sources.
The `dev/improve/` documents and scripts that this protocol names, and the `scripts/release/` trial that a serve side runs, lie within it.
Every file that a kit script sources lies within it too: `dev/improve/kit-closure.sh` checks that, and the commit-bin test fails on a source that the export lacks.
The round reads and runs the kit from `$IMPROVE_KIT_DIR`, which holds the `dev/` and `scripts/release/` trees and `scripts/home-paths.sh` of the revision that the runner names in `IMPROVE_KIT_REVISION`.
That revision is the one that the round's charliebot is built from, and the runner refuses a round whose kit and charliebot differ.
The clone is not the kit's source: the clone holds the round's own edits, so every `dev/improve/` path that the round reads or runs means its copy under `$IMPROVE_KIT_DIR`.
Step 9 names the kit revision.

The skills are the `skills/` tree of that same revision, and `$IMPROVE_SKILLS_DIR` holds them.
Every skill file the round reads comes from `$IMPROVE_SKILLS_DIR`, whatever text names it and whatever path that text gives.
A command names no other copy of a skill file, a fallback included, because `skill-reads.sh` counts every rooted skill path that the command names, whatever the command's result.
A codex round's discovery lists skills from `$IMPROVE_SKILLS_DIR` only: the runner links its codex home to that directory and turns off the host's skill roots, and the round's start refuses a round whose codex would list another path.
Any other copy of a skill, in a host's skill directory, a checkout or the clone, may differ from this revision.
A pull request does not merge while the round's event log or its review record reads a skill file from any other copy, and pr-merge names each such path.

Before the round's agent starts, the runner sets the clone to `origin/main`, the base of the round's topic: it fetches `origin` and detaches the clone's HEAD there.
Git runs the clone's own `dev/git-hooks`, so the hooks come from that checkout and not from the kit.
When the clone names no `core.hooksPath`, the runner sets it to `dev/git-hooks` in the same step, so the pushes of the round run the hook.
The runner keeps the clone's local branches and its earlier stashes.
Before the checkout it stashes the clone's uncommitted work, untracked files included, so the round starts on a clean tree; ignored files are not stashed.
A stash that git refuses, such as one over an unmerged index, ends the launch with exit 4 and changes no file.

The runner then ends the launch with exit 4 when the clone:

- is missing;
- sets `core.hooksPath` to a path other than `dev/git-hooks`;
- has no executable `dev/git-hooks/pre-push` in its tree;
- has an origin that is not `charlie-bot`.

The hooks check each commit before it can be pushed, so a clone without them is not this protocol's clone.

The uncommitted work of a stopped round stays in the clone's stash, so it cannot enter this round's commits.
The stash's message names the direction, the UTC time of the sync and the commit that the stopped round had checked out; the runner's stderr line names the stash by its commit.

Then enter the clone, fetch `origin`, and start every branch from `origin/main`:

    git fetch origin main

## Step 2: adopt an open pull request

List the open pull requests whose head branch starts with `improve/<direction>/` and that are ready for review (category rule):

    gh pr list --repo "$IMPROVE_REPOSITORY" --state open --limit 50 --json number,headRefName,createdAt,isDraft --jq \
      '.[] | select(.headRefName | startswith("improve/<direction>/")) | select(.isDraft | not)'

When more than one is open, take the oldest.
An adopted pull request is the whole round.
Switch the clone to its branch.
When the newest verdict comment (Step 6) names the current head and reports no issues, run Step 7.
Otherwise run Step 6: a head without a verdict gets the freshness step and its review, and a head whose verdict reports findings starts with its fixes.
When its newest comment starts `improve-waiting:`, read Step 8 first.
End the round after it closes, merged or abandoned, or after Step 7 leaves it open for a merge outside the round, and open no new pull request.
This rule finishes a started topic before a new one.

Go to Step 3 only when the list is empty, because an adopted pull request holds the round, and a draft is not adopted.

## Step 3: avoid in-flight files and abandoned topics

Read the in-flight files list in this round's launch directory.
The runner names that directory in `IMPROVE_LAUNCH_DIR`:

    "$IMPROVE_LAUNCH_DIR/inflight-files.txt"

The launcher runs `dev/improve/inflight-files.sh improve/<direction>/` on this host, because the other lines' worktrees exist only there.
The runner also adds the files that the other directions' clones change on the remote host, because those clones are standalone repositories that the launcher cannot see.
The list names live work only, and every source of it — this host's worktrees and the remote clones included — follows one contract: a source claims paths only while live work holds them.
A branch commit is landed when main carries its patch; otherwise it is unmerged.
An open pull request claims its files, whichever checkout holds its branch, except a draft whose last update is older than the window that `inflight-files.sh` names: that draft claims no file.
A worktree claims the paths of its unmerged commits since its merge base, and its uncommitted and untracked paths, while its owning task is open.
A worktree that no task names keeps its claim while its newest commit ahead of origin/main, or its newest changed, uncommitted or untracked path, is within the window that `inflight-files.sh` names (`NO_RECORD_CLAIM_DAYS`, 7 days), because operator work carries no run record; otherwise it names no path, and the list names it on stderr with its newest time. A process does not keep such a worktree claimed.
A tagged worktree that no open task's run names is closed, as a worktree whose owning task is closed: it names no path unless a process runs in it, and the list prints no notice for it. This is the one exception to the 7-day rule above: a tagged worktree with no run record (a run that ended between the worktree add and the `worktree_path` write) loses that claim and its stderr notice, because no run can resume such a worktree.
A worktree whose owning task is closed and whose branch has no open pull request names no path, whether its branch landed or not, unless a process runs in the worktree; the worktree stays on disk.
A branch whose head has a merged pull request names no committed path, unless one of its commits is later than that merge; its worktree's uncommitted paths keep the worktree's own rule.
A task owns a worktree when a run record under `data/runs/` of that task names the worktree and its directory name starts with the worktree's tag: the eight hex digits that end `charliebot-task-<number>-<8 hex>`. The owning session's event history, not a run's end, decides whether that task is open. The owner lookup reads run records only under the sessions that the task tree (`charliebot session tree`) lists as open, so a closed task's session directory is not opened.
Thread records under `threads/` are not read, because no thread record on the live home was written within `NO_RECORD_CLAIM_DAYS` and no code on main writes one (`thread_metadata_path` in the store has no caller outside tests). When either check stops holding, the thread-record walk returns, joined with the walk of session directories.
A clone holds one checkout, so its claim is the work of the branch that checkout carries: the paths of the checked-out branch's unmerged commits since its merge base and the clone's uncommitted and untracked paths are claimed while that direction's round runs — the runner's own round state, or a process in the clone, is the live signal — and a branch that the checkout does not carry claims no path; the branch stays in the clone, and its open pull request, when one exists, is already on the list through the pull-request source.
A clone or record that cannot be read stops the list with an error naming the condition.
The runner's own checkout names nothing at all.
Both computations read `origin/main` from a fetch made before they compare a branch against it, because a stale ref would make merged work look live.
The launcher fetches it from origin into `refs/improve/inflight/<branch prefix>` in this host's main checkout, and asks origin for each branch's head.
The runner reads origin once per round start: it lists origin's heads and fetches `origin/main` and the branches the clones carry into its direction clone, under `refs/improve/round-origin/<launch id>/`. The scan removes those refs when it ends.
Each other clone takes `origin/main` from that clone by a local fetch into `refs/improve/inflight/<direction>`, and compares each branch with that snapshot by a local fetch too, so the scan contacts no clone's origin, and no remote-tracking ref decides a branch's state.
A failed origin read or local transfer stops the round and names its clone.
Neither computation writes `refs/remotes/origin/main` or `FETCH_HEAD`: the directions start in a burst, so concurrent launches, rounds and operators fetch those shared refs themselves.
The claim rule, stated once here: a claim in the list refuses a diff only when the round's change newly conflicts with the claimant's work on that path, so a claimant that already conflicts with origin/main does not block a round that leaves that conflict as it is.
The test merges the claimant's commit twice with `git merge-tree --write-tree`, once with the round's head and once with origin/main, and compares the two merges. The commit is the claimant branch's tip on origin, or, for a `local-only` claim that names a commit, that commit (the local-only rule below). It is one function, `check_inflight_claims` in `dev/improve/claim-check.sh`.
`pr-create`, `pr-merge` and this Step run that same function, so they agree.
A claim refuses when the round's merge conflicts on the path and origin/main's merge does not. The refusal names the claimed path, the claimant branch and that the merge conflicts.
A claim that both merges conflict on refuses when the round's conflict regions cannot be matched in file order to regions in origin/main's merge by their text: a new region, an additional copy, or a wider or changed one. The refusal names the same three things.
A clean merge passes, and the check names it on stderr as `claim passed`.
A claim that passes while origin/main's merge also conflicts on its path is named stale against origin/main in its `claim passed` line, with its claimant and path: its owner needs to rebase the claimant branch onto main.
A generated lock file, such as `rust/Cargo.lock`, takes the merge test above like any other path, so a claim on it refuses only as that rule states, and a clean merge passes.
For `rust/Cargo.lock`, this test does not decide whether the merged lock matches the Rust manifests. The CI `rust-test` job runs `cargo nextest run --locked --profile ci` (`.github/workflows/ci.yml:217`). The landing gate waits for that run on the head before it queues the write, and a failure that the newest concluded main commit lacks refuses the head as `ci-failed` (`rust/crates/runtime/tasks/src/land/head_gate.rs`). The write then records `landed` at once: main's own CI is `scripts/release.sh`'s gate, not the landing's.
Other cases refuse, each named in the refusal, and none passes on an unknown result.
Uncommitted work that origin does not carry refuses (`local-only`, three fields), because no merge can test work that no commit holds.
A branch's commits that origin's copy of the branch does not hold (`local-only`, with the commit's id as a fourth field) are merge-tested on that commit, as an origin claim is.
The launch writes the objects that origin lacks of that commit as `local-only/<commit>.pack` beside the list, and the check imports the pack after it fetches origin's heads, because the pack builds on origin's commits.
A `local-only` claim whose pack is missing, or does not carry its commit, refuses with the cause named.
The pack lives in the launch directory and goes with it, so a merge after the round ends (`local-only` pack missing) refuses such a claim, and the round's evidence directory does not keep packs.
A claim whose merge with the round or with origin/main cannot be computed refuses with its cause: an origin claim whose claimant ref cannot be read from origin and that has no merged pull request with its head, a `local-only` claim whose pack is missing or does not carry its commit, an unreadable origin/main when a claim merge needs it, or a git failure.
An origin claim whose claimant ref cannot be read from origin is released, and passes as `claim released`, when a pull request with that head reads MERGED, because its work has reached origin/main.
The check covers the final diff, not only the topic's planned files.
Pick a topic, then run `dev/improve/claim-check.sh <branch> "$IMPROVE_LAUNCH_DIR/inflight-files.txt"` on its committed head before `pr-create`: it names each refused claim, and the round keeps the conflicting paths out of its diff rather than sending past a refusal.
Each refusal names the claimed path and its claimant, and nothing is sent or merged.
The list is the launch's snapshot, so a claim made after the launch is not in it.
A path whose only changes are landed commits is not listed. Every listed path prints as `path<TAB>branch`, naming the branch that carries it, with a third field when either of two cases holds: `absent-on-origin-main` when origin/main has no object at the path, and `local-only` when origin does not carry the claim's work. A claim that meets both cases carries both tokens, joined by a comma. A committed `local-only` claim also has a fourth field, the commit's id. Other claims have no third field:
- uncommitted work, with the branch of its dirty worktree and `local-only` among the tokens of its third field (three fields);
- an unmerged commit's path, with that commit's branch, which is `local-only` with the commit's id as a fourth field when origin's copy of the branch does not contain the commit the worktree holds;
- an open pull request's file, with its head branch.

A claim that the list marks `absent-on-origin-main` does not block a topic while origin/main still has no object at its path.
Once origin/main has the path, the marker is stale: the claim is merge-tested like any other, and `dev/improve/claim-check.sh` names the stale marker on stderr.
The round names each claim that the check passes, with its branch, and each such absent claim, in its report (Step 9).
The pull request body carries no such claim.

List the closed pull requests of this direction and read each `improve-abandoned:` comment:

    gh pr list --repo "$IMPROVE_REPOSITORY" --state closed --limit 500 --json headRefName,comments --jq \
      '.[] | select(.headRefName | startswith("improve/<direction>/"))
       | select(any(.comments[].body; startswith("improve-abandoned:"))) | .headRefName'

Read at least 500 closed pull requests: merged rounds fill a short list, and an older abandonment would drop out of it.
Skip every topic that a comment names.
The comment records a topic that already failed, and the round does not retry it.

## Step 4: finish one topic

Take one topic from the direction prompt.
Complete the topic in the clone: this round has no line cap and no file cap.
The round lands a whole topic, not a fragment.
For a fresh topic, create the branch with `git switch -c improve/<direction>/<topic slug> origin/main`.
The branch name records the topic for the abandoned-topic check.

A change that moves, renames or deletes code or a file updates every reference to the old name or path in the
repository, in the same pull request. Docs, comments, tests and CI path maps count, and a direction's Scope does not
limit them. Recorded data keeps its old text: a fixture, a golden or a captured reply, such as
`dev/poor-network/reply-fixture.txt`. The pull request body names each line of recorded data that keeps an old name,
as `<path>:<line>`.
`pr-create` refuses a diff that leaves a deleted or renamed path named outside recorded data, or a recorded line that
the body does not name, and it names each such line (`dev/improve/moved-references.sh`). That check spells each path in
full, so a bare file name or a renamed symbol is the round's to find.
A reference in a file whose claim the round's change newly conflicts with blocks the pull request, as Step 3 states.

When the topic touches `rust/`, run the checks from the `rust/` directory of the clone, on the remote host where
  the round already runs.
The remote host is the host that the host rule names for agent compiles, so the checks satisfy that rule.
The checks reach no other host, so the round uses neither the remote-run runner (`dev/remote-run/`) nor an ssh
  connection.
The round's profile home, `~/improve/home`, leaves `remote_run.hosts` unset by design.
Finding it unset is expected, and the round runs its checks directly in the clone.
The checks run cargo through `$IMPROVE_KIT_DIR/dev/improve/round-cargo.sh`, which builds into the direction's pinned
  target directory, `~/.cache/improve-target/<direction>`, which the write boundary allows.
The helper refuses a working directory outside the round clone, so the round builds only in its clone and the clone's
  products carry over to the next round.
The helper refuses `clean` in any position, because cargo clean would remove the pinned target directory; the runner
  alone trims that cache, before the round's agent starts.
A build from another checkout would write products that name that checkout's path, and the clone's next build would
  reuse them.
The round runs `round-cargo.sh check` for the workspace and `round-cargo.sh test` for each crate that the change
  touches.
The round limits its tests to those crates, because CI runs the full suite.
A test that fails inside the write boundary because the boundary refuses a path is reported as not run, with the refused
path named. The pull request's CI result decides for that test; the round reports it neither as passed nor as a round
defect.
The helper runs the builds with four build jobs at nice level 19, so the host's CPU stays with the other owners' builds.

## Step 5: write the evidence and open the pull request

The pull request's evidence carries numbers, commands and conclusions.
Keep every screenshot, measurement log and other evidence file in the round's evidence directory, `~/improve/<direction>/evidence/<UTC round start, YYYYMMDDTHHMMZ>/`, one directory per round.
Hourly rounds once overwrote each other's files under a per-day path, so the timestamp separates the rounds.
The clone holds code only.

Before a serve trial side runs, set `CHARLIEBOT_RELEASE_RUN_DIR` to that round directory and export it:

    export CHARLIEBOT_RELEASE_RUN_DIR=~/improve/<direction>/evidence/<UTC round start>

The side record stays in that directory. The trial and its measurement command write their raw output in the side output
location named by the record.
Without the variable the trial writes `$CHARLIEBOT_HOME/logs/release`, which the write boundary refuses, so the step fails.
The round's runner sets `CHARLIEBOT_TRIAL_PROBE_ANSWER` to the launch's probe answer, so the trial takes its probe model from that file rather than resolving `backends.calls.probe`, which only a server does.

Each serve trial side leaves one side record in the round directory, and the record names that side's unique raw output location.
The round keeps every side record, including the records of sides it discards.
A timing side writes all of its raw output, the trial's own output included, to `IMPROVE_SIDE_OUTPUT`, so no later side overwrites it.
The record fields are listed in the header of `$IMPROVE_KIT_DIR/dev/improve/trial-side.sh`.

The pull request names each screenshot by its file name and width, at the widths and states that the Web UI Changes rule in `AGENTS.md` sets.
The pull request names no link to an evidence file and no host path; the evidence text stands on its own.
A pull request that cites a timing or memory figure names each record that produced the figure: a side record for a serve trial side, or a poor-network run for a poor-network bench figure.
A poor-network run is one run directory that `dev/poor-network/run.sh` writes.
Each cited side record has its own line, which starts with `Side record:` and ends with the record's file name.
Each side of a cited poor-network run has its own line, which starts with `Poor-network run:` and carries the run id, the side, and the full commit sha that side measured.
The round's evidence directory holds each cited run's result files under `extra/poor-network-rows/<run id>/`.
The merge gate refuses a `Poor-network run:` line when those result files are absent from the evidence directory, or when they record a different commit for that side, and it names the line in its refusal.
The sentence that states a figure names the side that produced it.
Each cited side record is complete, and its raw output location holds the side's output.
A first-screen side that exits 1 is complete as well, when its output holds the judge's verdict for each window size: exit 1 is that side's finding, and exit 2 (the check did not run) is refused. The side writes that timeline into its output directory as `first-screen-timeline.json`, so a side record cites it with no copy.
A pull request that cites such a record lists each side's findings in its body, and the review judges whether the after side is free of the findings the fix targets.
A ready pull request names at least one side record when the round's evidence directory holds side records.
Step 9 carries the evidence files to the user.

Push the branch and open one pull request against `main` through the posting script:

    $IMPROVE_KIT_DIR/dev/improve/github-post.sh push -u origin improve/<direction>/<topic slug>
    $IMPROVE_KIT_DIR/dev/improve/github-post.sh pr-create --title "<topic>" --body-file <body file> --evidence-dir <the round's evidence directory> --base main --head improve/<direction>/<topic slug>

When the body names pending measurements, add `--draft` to the pr-create command (category rule).

The body carries the direction's evidence under a `## Evidence` heading; the `contract-check` job of `pr-body.yml` rejects a pull request without it.
One pull request per round is the unit that CI and the reviewer check.

## Step 6: make the head current, then review the diff

The freshness step decides whether the head needs a rebase onto the latest `origin/main`, and then runs the checks that follow it.
The round runs the freshness step before every review, so each verdict reads the head that merges.

The freshness step has three parts:

- Check the head's freshness with `$IMPROVE_KIT_DIR/dev/improve/freshness-check.sh` on the current head.
  The check reads `origin/main` into a ref of its own process and decides from the paths that `main` changed since the head's base, the paths the pull request changes, and a merge dry run.
  Exit 0 means the rebase may be skipped: keep the existing head and its checks, and go on to the check wait.
  Exit 1 means a rebase is required: rebase the branch onto the latest `origin/main`, and when the rebase moves the head, push the rebased head through the posting script with `--force-with-lease`.
  The rebase, or the clean freshness check, proves that the topic still applies to today's `main`.
  A conflict that the round cannot resolve abandons the pull request, as the abandon rule of Step 7 describes.
  Exit 2 means the check could not decide: stop the freshness step and report the cause it names on stderr; the round never skips the rebase silently.
- Wait for the checks of the head.
  Checks that a push has not registered yet read as empty, so the round reads them again until they appear.
  A red check whose failure the newest concluded main commit also has is inherited and does not hold the merge. If
  that commit lacks a failure and the head's newer base has pending runs, the round waits for the base; the failure is
  inherited if the base's completed run has it too. Any other red check takes the fix steps of Step 7, and the fixed
  head runs the freshness step again.
  A check that a newer head or a merge cancelled is superseded, not red: the round reads the checks of the head it
  has now, and takes no fix step for a cancelled check of an older head.
  A check whose newest run is cancelled or skipped, with no newer run of it, holds no verdict: the round reruns that
  check and waits again.
- With the checks green or inherited, confirm that the pull request still carries a diff against `origin/main`.
  An empty diff means that the topic already landed: close the pull request as a duplicate through the posting script,
  with the comment `improve-abandoned: <topic> — duplicate of #<N>`, naming the landed pull request.

The review is an independent check that the topic is complete and correct.
The review runs on the backend that `backends.calls.improve_review` selects in the host's `config.yaml`, and the round names no model, option or agent CLI for it.
`$IMPROVE_KIT_DIR/dev/improve/review-run.sh` is the only way a round starts a review; its header states its arguments.
Its `start` mode builds the review input through `review-task.sh`, including a rerun, and starts the review as a round job, so the review runs in the round cgroup and outlives the call that starts it.
Its `wait` mode returns within one tool call's limit: exit 0 when the review wrote a verdict and exited 0, exit 1 when it ended with no verdict or a non-zero status, or when its job ended with no `review.status` (its ended record is named), and exit 3 while the review still runs, when the round calls it again.
The line's dispatch note may hold one section headed `### Settled items`, which lists items the line has settled.
Every review input includes that section verbatim, and the review treats each item as a decision, not a finding.
When the section is absent, the review input stays unchanged.
A note with two such sections or a section with no item stops the launch with exit 1.
The round passes its evidence directory to the launcher for every review, whatever the round's direction, so the review reads the screenshots that the pull request body names, if it names any.
The review's credential reaches only the review process.
The review's working directory is a scratch directory outside the clone, and it is not a git checkout.
The review prompt has the reviewer clone the repository into that directory, and the reviewer's git commands run only in that clone.
The review's `gh` calls name the repository, because gh cannot resolve it from the scratch directory.
The round makes the scratch directory with `mktemp -d` under its TMPDIR, before it starts the review.
The write boundary allows the scratch directory, the session directory and the evidence directory, and denies every other write.
The review's git transport has connect and keepalive timeouts, so a stalled fetch ends the review instead of hanging it.
The verdict is the review's final text, which the launcher keeps as `verdict.txt` in the scratch directory.
The raw event stream stays in the review's working directory as `events.ndjson`.
When each review ends, whether it passed or failed, the launcher records it in the round's evidence directory under the review's order `<n>` in the round, counted from 1.
`review-<n>-verdict.txt` holds the verdict text, whether or not the review is posted, and `review-<n>-events.ndjson` holds a copy of the event stream.
`review-<n>.status` holds four lines: `review=<n>`, `head=<sha>` (the pull request's head sha that the launcher read at start), `exit_status=<n>` and `cause=<one line>`.
A later review of the same round leaves those files of each earlier review in place.
`review.status` and `review-events.ndjson` are the readers' copies of the round's last review: a review's end writes them and a later review's start clears them, so they never show an earlier review.
The cause names the backend's error line, the signal that stopped the review, an OOM kill, or an empty verdict.
A review whose job ends before it writes `review.status` leaves `review-<n>-ended.txt` instead: its order, head, start and end times, its exit status or signal (`unknown` when the job's keeper ended with the review and wrote no exit status), and the cause.
The job's `review.log` is kept beside it as `review-<n>-review.log`, so the log survives the next round's start, which empties the scratch directory.
The review keeps its order, and the next review of the round takes the next number.
The kept copies stay with the evidence directory after the round, and Step 7 reads the last review's `review-events.ndjson` at the merge.
A review that fails names its cause in its `review-<n>.status`, or, when it ended with no `review.status`, names its `review-<n>-ended.txt` in `wait`'s stderr. The round quotes that record, or `review.status`, in its final message.
Each review's scratch directory and its `events.ndjson` stay on disk until the next round's start (Step 1), whether the review passed or failed.
A failed review's scratch directory is named in the round's final message.

The round posts each verdict as one pull-request comment through `$IMPROVE_KIT_DIR/dev/improve/github-post.sh pr-comment --body-file <review file> --verdict-head <sha> <PR>`, with `--verdict-head` naming the full head sha that the review read and `<PR>` naming the pull request's number. The script refuses a call that names no pull request.
The script refuses a head that is not the pull request's full current head sha, and posts nothing on a refusal.
The review file is the verdict text with one line at its end, `Round start: <the round's start stamp>`, which names the round's evidence directory.
That comment is the verdict comment: it carries the verdict without the event stream, and `pr-merge` reads its head sha.
A verdict is clean when it reports no issues; otherwise it reports findings.
A verdict with findings is acted on: the round fixes every finding on the same branch, pushes the fix, runs the freshness step on the fixed head, and reruns this same review, with the same launch and a new scratch directory, once on that head.
A round runs at most two reviews, so that rerun is its last review.
When the rerun reports findings, the round leaves the pull request open.
Its verdict comment names the head and the open findings, and Step 2 adopts the pull request in the next round.
A review that cannot run or fails leaves the pull request open, and the round reports the reason in its final message.
Every wait of a round stays inside the round's run until the verdict is posted and the merge or no-PR outcome is reached.
The round has no wake: no trigger registers for it.
A silent skip breaks the protocol.

## Step 7: land the pull request or abandon it

Merge only when the merge head carries a clean verdict and the pull request is ready for review (category rule).
A round merges its pull request inside the round unless its direction's setting turns round merges off.
When that setting is off, the round does not merge its pull request by any other call: `pr-merge` refuses the merge inside the round, and the round ends with its pull request open.
A merge outside a round then lands the pull request through `dev/improve/merge-outside-round-fresh.sh`.
Every merge head has passed the freshness step and its review, so the checks that the freshness step watched cover it.
A head change after the verdict makes that verdict stale: a review fix, a rebase, an update from main, a CI fix or any other push.
A pure update from main with no conflict is a head change too, and it keeps no earlier verdict.
The new head then goes through Step 6, and the round counts that review against its two reviews.
When the round has no review left for the new head, it leaves the pull request open and ends the round; Step 2 adopts it in the next round.
When the pull request is a draft, leave it open for its runner and end the round after its verdict.

Before the merge, the pull request's title and body describe its final commits.
When the branch gained commits after the description was written, update the title and body through `$IMPROVE_KIT_DIR/dev/improve/github-post.sh pr-edit <PR>`.
Keep the body's `## Evidence` section.

Read GitHub's `mergeable` state of the pull request. When GitHub has not computed it yet, read it again.

- When GitHub reports the pull request mergeable, merge the reviewed head without a rebase, unless exit 77 (below)
  refuses it.
  Mergeable means that the topic still applies to today's `main`: the freshness step proves that, by its rebase or
  by its clean conditional freshness check. GitHub's squash applies the head to the current `main` at merge time.
- When GitHub reports a conflict with `main`, rebase onto the latest `origin/main`, resolve each conflict, and push the
  resolved head through the posting script with `--force-with-lease`.
  The resolved head is a head change: it goes through Step 6, and its review counts against the two reviews.
- When a conflict cannot be resolved, abort the rebase and abandon the pull request: write
  `improve-abandoned: <topic> — conflict with origin/main` into a comment file and close it through the posting script's `pr-close --comment-file <file> <PR>`.
  The abort restores the branch as it was before the rebase, so the clone is left clean for the next round.

Every `improve-abandoned:` and `improve-waiting:` comment goes through the posting script.
The comment records the topic for the next round.

The merge names the evidence directory of the round whose newest verdict names the merge head.
That round is this round, or, for an adopted pull request or a merge after the round ends, the round that the newest verdict comment's `Round start:` line names.
That directory is `~/improve/<direction>/evidence/<Round start>/`.

The round keeps four facts in that directory: `inflight-files.txt`, the in-flight list the round read; `round-events.ndjson`, the round's event log as it stands at the round's end; `kit-revision`, the round's kit revision, which names its skills; and `repository`, the round's GitHub repository (`HOST/OWNER/REPO`), which names the repository that the merge's `gh` calls act on.
The runner copies them at the round's cleanup, before it removes the launch directory.
A copy that fails keeps the launch directory and names the file on the runner's stderr; a merge after the round then refuses on that file.
A merge outside a round checks its claims against an in-flight list built at merge time, and its round skill reads against the event log and kit revision.
The evidence's `inflight-files.txt` stays the round's record: no merge's claim check reads it, although a merge still needs the file present among the four facts.
`dev/improve/merge-outside-round-fresh.sh --evidence-dir <dir> [--review-record <file>] <PR>` is the one way to merge outside a round.
Run it on the host that holds the task worktrees, where the round launches run `dev/improve/inflight-files.sh`.
It builds the in-flight list as it stands at the merge, with the local-only packs, and writes beside the list `inflight-files.record`, which names the list's sha256 and build time, and `repository`.
It then sends that directory to the round host in one ssh call, and the round host's kit for this checkout's revision, `~/improve/runner/bin/<revision>/kit/dev/improve/merge-outside-round.sh --claims-dir <dir>`, checks the merge with it.
The revision is this checkout's HEAD, the release that built the list; a checkout whose `dev/improve` differs from HEAD refuses.
A round host with no kit for that revision refuses the merge before any GitHub call and names the revision: a round launch at that revision installs the kit, and the merge waits for it. The launch fetches the revision from origin, so a revision that origin lacks waits for its push.
The merge never reads the runner's `bin/charliebot` link and never moves it, so a merge after a release switch runs the released kit even while the live rounds run the previous one.
The merge's output names the list it checked after pr-merge's readback (`claim list checked: ... sha256 ..., built ...`), and then the kit revision it ran (`kit revision: <revision>`).
A failed build stops the merge with the builder's error and sends nothing: a merge never falls back to the launch list.
A pr-create outside a round checks its claims against a list built at call time, never the launch list: `dev/improve/create-outside-round-fresh.sh --evidence-dir <dir> --body-file <file> pr-create [arguments...]` builds it on the host with the task worktrees, as a merge builds its list, and sends it with the body to the round host. The round host's `github-post-outside-round.sh pr-create --claims-dir <dir>` checks the claims against that directory's record. A launch list can keep a claim after its claimant closes (its snapshot is the round's record, copied at the round's end), so no outside pr-create reads it for claims.
The round host is the improve host that ran the round.
A merge outside a round checks its round skill reads against the skills tree of the evidence's kit revision, read from the round host's runner checkout (`~/improve/runner/charlie-bot`, whose git content holds each kit revision the runner built); a revision whose tree the checkout lacks stops the merge and names it, and no other revision's skills stand in for it.
A merge outside a round runs its checks on the round host and reads the evidence directory there.
Outside a round, every github-post.sh verb other than pr-merge goes through the kit entry point `dev/improve/github-post-outside-round.sh <verb> ...`. Every merge goes through `merge-outside-round-fresh.sh`, which runs the round host's `merge-outside-round.sh` of the checkout's revision. A pr-create outside a round goes through `create-outside-round-fresh.sh`, which runs the round host's `github-post-outside-round.sh` of the checkout's revision with its claim directory. The merge and pr-create entries build their claim directory with one owner, `dev/improve/fresh-claims.sh`. Those entries and `github-post-outside-round.sh` share one setup, `dev/improve/outside-round.sh`.
The entry points run the call in the round's environment: `CHARLIEBOT_HOME` is the round profile home, which holds the one leak patterns file, and the charliebot, gh and kit of one revision do the call.
A merge's revision is the kit it runs from, `bin/<revision>/`, and a merge run from any other directory refuses by name.
The other entries use the live revision, the one that the runner's `bin/charliebot` link names, the revision of the latest launch.
Before any call to GitHub, the entry point checks each item the call needs, including the round profile home and its leak patterns file, and a missing item stops it with a named refusal.
A merge's landing-queue entry is pushed over SSH, as a round's push is: `merge-outside-round.sh` checks that the clone's origin names a GitHub repository and that `ssh -G` names a readable identity key for its host, then sets the clone's SSH push URL for that one call, so no config or credential is written.
A pr-create outside a round names the evidence directory with `--evidence-dir`, which supplies its screenshots, its review records and its repository fact.
Outside a round, pr-comment, pr-close and pr-edit name their repository with `--repo <host/owner/repo>`.
Push needs neither an evidence directory nor `--repo`.
An `--evidence-dir` given as a relative path resolves against the current directory; a path that does not resolve is refused by name as relative.
Before the merge's claim check, the merge entry fetches the pull request's head (`refs/pull/<number>/head`) into the current clone, so the check reads that head.
A claim check that cannot find the round head in the clone names `missing object <sha>` and no conflict.

- The merge names that directory with `--evidence-dir`. A merge outside a round needs it.
- A pull request whose body names a screenshot file also passes `--review-record <that directory>/review-events.ndjson`.
  The check reads the record for a web page change, and it refuses a web page change whose body names no screenshot.
  The merge reads the review backend type from `<that directory>/review/option.json`, the review's launch record that
  the round keeps there, and the check reads the record in that backend type's format (with a Codex review's rollout
  kept under `<that directory>/review-codex`).
- A pull request whose body names no screenshot file merges without `--review-record`.

After the merge attempt or the queue bound, pr-merge reports the state and head that GitHub reads back.
A `MERGED` result names the reviewed head and merge commit; an `OPEN` result names the current head and reason.
A round report names a merged head only when GitHub reads `MERGED` at that head.
An unreadable readback names its failure and leaves the merge state unconfirmed.
Exit 0 means merged at the reviewed head. Exit 1 means nothing merged: GitHub refused the merge, the head moved while the merge waited, or a check of the head
fails in a way main lacks or does not settle within the bound. The output names each such failure with its run link, or
the check that did not finish.
Exit 4 means GitHub does not confirm a merge at the reviewed head; the report includes the readback state.

Every merge holds the landing queue's turn, so merges reach the base branch in the order their checks passed.
The merge waits for the head's checks before it enters the queue or takes the turn. A merge whose head passes a check
that the newest concluded main commit fails takes the front of the queue, behind the holder of the turn; any other
merge's entry is ordered
by the CI-pass time of its head. While the merge waits, the entry stays queued and keeps that place until the merge, a head move or the end of the wait.
Inside a round, the wait runs in a holder job that the round's cgroup keeps alive past the call. The call waits in the foreground for the job's result for at most 780 seconds, below the round's 900-second tool-call limit.
Exit 76 means the holder still waits at that bound: nothing merged, the entry stays queued, and the round reruns the same pr-merge, which resumes the wait with no second review of an unchanged head.
Exit 75 means the queue's four-hour bound was reached: the entry was removed, and no merge was sent.
Exit 77 means origin/main holds a commit that the reviewed head lacks and that changes a file the pull request changes: nothing merged, even when GitHub reads the pull request mergeable (`dev/improve/main-movement.sh`).
The round then rebases the pull request onto the latest `origin/main` and reviews the rebased head (Step 6); that review counts against the round's two reviews.
A merge outside a round leaves the pull request open, and Step 2 of the next round adopts it.
When the main-movement check cannot run, pr-merge exits 2: nothing merged, and stderr names the cause.
When GitHub reads `OPEN` at the reviewed head, an adoption round retries the merge.
The report includes GitHub's readback state, because the pull request may have changed while it waited.
Outside a round the call itself waits in the foreground for at most 780 seconds. Exit 75 at that bound removes the entry, and the caller reruns the merge. The head's checks wait under the same bound, before any entry exists: a check still unsettled at the bound, or one whose result cannot be read, makes pr-merge exit 1 and name the check, and nothing queues.
Every merge also pins GitHub's merge to the head that the verdict reviewed (`--match-head-commit`), inside a round and outside one alike, so a push during the turn wait cannot merge unreviewed code. A head move during the wait ends the wait: the entry is released, nothing merges, and pr-merge exits 1 with the pull request open at the new head, which needs its own review before a merge. GitHub's refusal of a merge at a moved head gives the same exit. A head read that fails or reads empty during the wait does not end it: pr-merge prints a line, the entry keeps its place, and the next poll reads the head again.

When the newest verdict comment has no `Round start:` line, or that directory is missing, or the body names a screenshot file and the record is missing, the merge needs a new review.
A merge outside a round also needs a new review when that directory lacks one of the four facts; the entry point names the missing file and sends nothing.
The round reviews the head again (Step 6) before the merge, and the merge then names this round's directory.
When a merge outside a round needs that new review, it leaves the pull request open, and Step 2 of the next round adopts it.

The merge checks the verdict on its head, a web page change's screenshots, and the review record's reads of the
screenshots that the body names. Its squash message comes from the pull request's title and body, which the posting
script checks before it sends them.
`charliebot land` squashes a linear branch of several commits into one commit on main, whose subject is its `--title`
and whose body is its `--body` or `--body-file` text followed by the squashed commit subjects. A branch that contains a
merge keeps its history while main has not moved; once main has moved, it lands as one commit on main whose tree is the
branch merged into main, and a conflict in that merge refuses the landing.

Read a red check with `gh run view <run-id> --repo "$IMPROVE_REPOSITORY" --log-failed`.
The failure class selects the fix steps below.

A failure inside this diff earns at most two fixes on the same branch.
Each fix pulls the branch with `git pull --ff-only`, fixes the failure, pushes through the posting script, and watches the checks again.
The fixed head then goes through Step 6 again.
When the check stays red after the second fix, abandon the pull request with `improve-abandoned: <topic> — <reason>` in a comment file, through `pr-close` as above.

Name the topic in the comment, because Step 3 reads it to skip the topic on the next round.

A failure outside this diff takes these steps.
Each step either clears the failure or names the main run that blocks the merge.

1. Update the branch from `main` with `gh api --hostname "${IMPROVE_REPOSITORY%%/*}" -X PUT "repos/${IMPROVE_REPOSITORY#*/}/pulls/<PR>/update-branch"`, and watch the new
   checks. `gh 2.45` has no `pr update-branch` command, so use the REST endpoint. It merges `main` into the pull request
   branch and keeps its existing commits in the review scope.
2. When the endpoint reports that no update is needed, rerun the failed jobs with
   `gh run rerun <run-id> --repo "$IMPROVE_REPOSITORY" --failed`, and watch again.
3. When the checks pass, the head goes through Step 6 when it has no clean verdict, and to the merge above when it has one.
4. When the check is red again, read main's CI state.
5. When the main run failed, run Step 8.
   When the repair merges, start these steps again at step 1.
6. When the repair returns with main still failed, leave the pull request open with an
   `improve-waiting: main fails <check> at <sha>` comment file, posted through the posting script, and end the round.
   The failing main run's id goes in the round report and the line note, not in the comment.
7. When the main run passed, the failure comes from this diff: apply the inside-diff fix steps.

## Step 8: repair main first when main is red

Main's CI state is the newest run of `ci.yml` on `main`:

    gh run list --repo "$IMPROVE_REPOSITORY" --branch main --workflow ci.yml --limit 1 --json databaseId,status,conclusion,headSha

`--workflow` takes the workflow's file name, which stays unique when a display name is shared or changed.

When that run is in progress, wait for it by re-checking in calls of 60 seconds or less.
Each call reads the run once with `gh run view <run-id> --repo "$IMPROVE_REPOSITORY" --json status,conclusion`.
The round's guard refuses `gh run watch` and `gh pr checks --watch`: a watch waits past the round's 60-second limit, and each of its polls spends the host's shared REST quota.

When that run failed, repair `main` before this round continues.
A red main turns every direction's checks red, so the repair comes first.

The repair branch is the fixed name `main-repair/current`.
All five directions share one repair at a time, and the branch is the placeholder.
The merge deletes it, because the repository sets `delete_branch_on_merge`, and an abandoned repair closes with `--delete-branch`; either way the next repair can take the branch.

Before building a fix, read the branch and the open pull requests:

    git ls-remote origin refs/heads/main-repair/current
    gh pr list --repo "$IMPROVE_REPOSITORY" --state open --json headRefName --jq '.[].headRefName' | grep '^main-repair/'

When the branch exists with an open pull request, a repair already holds it: another direction's, or this direction's own repair that Step 7 left open under round merges off.
A second repair would race the first for the same branch, so this round waits: write an `improve-waiting: main repair held by an open repair` comment file, post it on this round's pull request through the posting script, and end the round.

When the branch exists with no open pull request, the round that pushed it died before it opened one.
Check out the branch, open its pull request through the posting script with the round's evidence directory, and continue
at repair step 5:

    git fetch origin main-repair/current
    git switch -c main-repair/current origin/main-repair/current
    $IMPROVE_KIT_DIR/dev/improve/github-post.sh pr-create --title "<repair topic>" --body-file <body file> --evidence-dir <the round's evidence directory> --head main-repair/current

A "pull request already exists" refusal means that another direction opened it first: wait as above.

When the branch is absent, this round repairs `main` with the steps below.
These steps return `main` to green and resume the step that needed it.

1. Read the failure with `gh run view <run-id> --repo "$IMPROVE_REPOSITORY" --log-failed`.
2. When `gh run view <run-id> --repo "$IMPROVE_REPOSITORY" --json attempt` reads 1, rerun the failed jobs once with `gh run rerun <run-id> --repo "$IMPROVE_REPOSITORY" --failed`.
   Watch the run after the rerun.
   A green rerun returns to the sending step with main green.
3. When the failure names its fix, create `main-repair/current` from the failing main sha, apply the fix, commit it, and push it without force:

       git switch -c main-repair/current origin/main
       $IMPROVE_KIT_DIR/dev/improve/github-post.sh push origin HEAD:refs/heads/main-repair/current

   A named fix is safe to apply without a design decision.
   A failing test without its expected value in the log names no fix, because a guessed value would hide the regression.
   A rejected push means another direction pushed its repair first: wait as above.
   The two repair commits do not contain each other, so GitHub refuses the second non-force push.
4. Open the pull request through the posting script, with `--head main-repair/current`.
   A red check follows the inside-diff fix steps with the same two-fix budget.
5. Confirm that the repair still carries a diff against a fresh `origin/main`.
   An emptied repair has nothing to merge, so close it through the posting script with `--delete-branch` and a comment file that reads `improve-abandoned: main repair — nothing left to merge`, then return to the sending step.
6. Review the repair pull request with Step 6 and act on its findings.
   A repair lands on `main` as well, so it gets the same review as a topic.
   When the direction turns round merges off, the round does not merge the repair (Step 7): it leaves the repair open and returns to the sending step with main still failed, so a merge outside the round lands it.
   Otherwise, once the repair is green and its merge head carries a clean verdict, merge it as Step 7 states.
   Then wait for the merge's main run in calls of 60 seconds or less, as the main-CI wait above does, and return to the sending step.
7. When the failure names no fix, or the repair pull request is abandoned,
   return to the sending step with main still failed.

When the newest comment of an adopted pull request starts `improve-waiting:`, read main's CI state first.
When the main run failed, repair main by the steps above.
When the repair returns with main still failed, end the round with no change.
When the main run passed, start at step 1 of the outside-diff steps above.

## Step 9: report once at the end

Before the round ends, write the round's final report to `report.md` in its evidence directory.
The round ends when that file exists. A turn that ends without it is resumed: the runner continues your session
with a continuation prompt, up to three times.
The report carries the same content as the final message, so it survives a lost final message.
The evidence directory stays after the round: it holds the round's screenshots, measurement logs and review record.

Write one final message at the end of the round.
It names:

- the topic;
- each dropped claim from `"$IMPROVE_LAUNCH_DIR/inflight-files-notices.txt"`: a worktree with its newest time, or a branch with its merged pull request and merge time;
- each claim that the claim check passed, with its branch, and each claim marked `absent-on-origin-main` that the round passed, as Step 3 requires;
- the kit revision, which the round reads from `IMPROVE_KIT_REVISION`;
- the pull-request link;
- the merge state from pr-merge's readback (Step 7): `MERGED` with the merge commit, `OPEN` with the reason, or unconfirmed when the readback failed. A report names a merged head only for a pull request that reads `MERGED` at that head, and it reports a pull request that reads `OPEN` as open;
- each run id that the round read, such as the failing main run, since the pull request text carries none;
- the evidence summary;
- for a pull request that names screenshots, each named screenshot and whether the review read it, as its review record shows;
- the absolute path of the round's evidence directory on the remote host.

It names no file-server URL, because the remote host holds no CharlieBot URL and the round constructs none.
The message wakes the task session, which replies to the user.

The task session mints the file-server links for the report from the copy that the launcher places at `~/improve/<direction>/evidence/<round>/` on the task host after the round.
Its reply carries those links, and a reader who opens one reads that copy, because the evidence files themselves stay on the remote host.
No evidence link appears on GitHub.

When the round opened no pull request, it gives the reason.
A round that cannot finish its wait leaves its pull request open and reports that.
Step 2 adopts the pull request in the next round, so the wait resumes without a new topic.
