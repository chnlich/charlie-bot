# charlie-bot Repository Guide

## Coding Standards
- Google Code Style, 2-space indentation. Rust width is 100 columns (`rust/rustfmt.toml`); other code keeps 120.
- `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` (from `rust/`) gate the Rust code.
- `scripts/` holds what a CharlieBot operator runs on their own host; repo maintenance tools and the improve and development cron prompts
  live in `dev/`.
- Keep key files small (`dev/check-key-file-growth.sh`).
- Before work whose goal is speed, latency, throughput or resource use, read section Outcome of skill `improve-worker`.

### Web UI

Each row, strip or label that a UI change adds shows information the user reads, so screen space goes to content and
controls.

### Module Boundaries

- Keep features behind clean module boundaries, including features used only by other installs.
- Simplify shared modules by removing import cycles and backend-specific branches.
- Estimate deletion cost from references outside a feature's module; source-file line counts understate that cost.
- Serve every backend, tool, field and session origin through one mechanism. A call takes its backend from the
  `backends` config; code and instruction text name no model, option, pool or gateway (`charliebot backend check`).
  The execution role decides a session's capabilities; its origin attaches only the channel or schedule binding
  (`dev/check-session-origin.sh`).

## Web UI Changes

A change to what a page shows or serves goes through `implement` and lands with `charliebot land` or
`dev/improve/github-post.sh pr-merge`; `charliebot land --help` gives the evidence format and the exemptions. A
quick-edit that would alter a page stops and reports that.
- Before the commit is handed over for review, capture each changed state (open trays, menus and dialogs too)
  at every size in `dev/window-sizes.json`, in the input mode the file gives that size (touch or desktop),
  filled with the longest real content the page shows in use, the whole screen with every related change
  applied. A serve trial serves only a commit, so commit locally first. Keep the files out of the commit.
- As reviewer, compare each screenshot with the approved demo (in an improve round, with the round's before screenshot).
  Refuse the landing on overlap, clipping, a missing control or a missing screenshot.
- A change that fixes a web bug that the user reported adds or extends a browser test under `web/tests/` that
  calls `saveProofScreenshot`, runs `node dev/web-bug-proof.mjs` (its header gives the arguments) against the commit
  before the fix, and names the two pictures and the verdict in the pull request. When honest attempts do not
  reproduce the bug, the pull request says what was tried and why, and the reviewer judges the fix by the screenshots
  above. The reviewer refuses a landing that has neither the "proved" verdict nor that statement. A bug that the
  server's answer causes takes a Rust test that fails before the fix and passes after it instead, and the pull request
  says so.

## Test and Verification

- When `charliebot config get remote_run.hosts` prints build hosts, run compiles and tests through `dev/remote-run/`
  (`run.sh` for any command, `cargo-slot.sh` for Cargo; see its README). With the key unset, run a full-workspace
  compile through `charliebot compile-run -- ...` when `charliebot compile-run --help` succeeds; otherwise, with no
  build hosts, run it directly. This fallback covers compiles and tests only.
- Rust tests: `cargo test --workspace --locked` from `rust/`; it skips the `#[ignore = "integration"]` tests.
  Run a crate's ignored tests with `cargo nextest run --locked --profile improve-round --run-ignored all --workspace
  -E 'package(=<crate>)'`: one process for each test, as in CI (the profile leaves some tests to CI,
  `rust/.config/nextest.toml`).
  `dev/check-pre-land.sh` (static checks, fmt, structure tests) runs in `charliebot land` before it writes main.
  Frontend tests: `node --test` from `web/`.
- When the runner exits 86 or 87, end the run and report the blocker with the link it prints.
- Reproduce a load-sensitive failure by forcing interleaving.

### Script Tests

- Test a repository shell script with `charliebot-shell-harness` (`rust/README.md`, "Shell-script tests"). Stubs are
  shell scripts or Rust programs, never interpreters.

### Live Verification

- Verify changes on a synthetic `CHARLIEBOT_HOME`. A verification that starts, stops, restarts or kills a server process
  (a trial server on that home included) runs on a build host through `dev/remote-run/`; with the charliebot CLI and no
  `remote_run.hosts`, it does not run. The caller host does read-only verification (state, logs, API replies), and a host
  without the CLI runs the command directly. Improve-kit serve trials follow `dev/improve/landing.md`.
- A test or experiment about process parents, signals, service managers or restarts runs in its own PID namespace, in a
  throwaway user manager, or on a build host. On the live host it signals only a pid it started and recorded: an orphan's
  parent is the nearest subreaper, which can be the user manager itself.
- A scratch home gets a fresh path, and only that path is deleted. Copy a staged session directory with its CLI continuity
  files. Remove agent CLIs from `PATH` for a probe and assert it launches zero child processes.
- Stop an isolated home's server only after every test run ends and its child-process count is zero; a `restart_reattach`
  backend run outlives the server, so check it separately.

### Model-Based Checks

- Gate exit codes on mechanical answer shape. Print model judgments for a human to assess.
- Judge glossary probes against the page's declared reader model. Expect repeated probe rounds on real pages.

## Git Conventions
- When a change writes a stored record the live release cannot read, add a `Rollback-step: <text>` commit
  trailer describing the recovery step, and ask for it in review. A change that needs no step carries no
  trailer; the release follower counts a step that begins with the word `none` as no step.
- Commit frequently with descriptive messages
- Format: `type(scope): description` (feat, fix, refactor, test, docs)
- Make atomic commits (one logical change per commit)

## Public Text

A public repository shows an outsider its commit messages, pull request titles, bodies and comments, code comments,
test names and test data. Each gives its reason in general words and made-up data; the real case stays in the session.

- A failing case is told by the program's behavior (input form, cost, frequency).
- A story, quote, conversation, amount or work of a real person, team or employer is replaced as a whole by an
  invented one, since masking the names keeps the story readable.
- A commit or pull request text does not point to the real case or say that something was replaced.
- Timings, counts, dates of faults, run, round and session ids, and measured limits stay allowed.
