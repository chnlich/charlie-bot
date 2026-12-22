# charlie-bot Repository Guide

## Coding Standards
- Google Code Style
- 2-space indentation. Rust width is 100 columns (`rust/rustfmt.toml`); other code keeps the 120-column limit.
  A crate with a legacy `rustfmt.toml` is migrated by deleting it and formatting that crate.
- `rustfmt` and `clippy` gate the Rust code: `cargo fmt --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` from `rust/`. Run the clippy gate through
  `dev/remote-run/cargo-slot.sh` when `remote_run.hosts` is set.
- `scripts/` holds the scripts a CharlieBot operator runs on their own host (install, server launch, skill sync, backend preflight); repo maintenance tools (leak checks, git hooks, browser and live harnesses, builds, eval runners) and the improve cron prompts (the landing protocol, the five direction prompts and `inflight-files.sh`) live in `dev/`.
- Keep key files small (`dev/check-key-file-growth.sh`).

### Web UI

Each row, strip or label that a UI change adds shows information that the user reads.
The screen space then goes to content and controls.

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
- Before you commit, capture each changed state (open trays, menus and dialogs too) at every size in
  `dev/window-sizes.json`, filled with the longest real content the page shows in use, the whole screen with every
  related change applied. Keep the files out of the commit.
- As reviewer, compare each screenshot with the approved demo (in an improve round, with the round's before screenshot).
  Refuse the landing on overlap, clipping, a missing control or a missing screenshot.

## Test and Verification

- Route compiles and tests by `remote_run.hosts`: when `charliebot config get remote_run.hosts` prints the build hosts,
  run them through `dev/remote-run/`, which picks the host for the run by its tree and free space (see its README,
  "Build hosts"), using `run.sh` for any command and `cargo-slot.sh` for Cargo. When no charliebot CLI is on `PATH`
  (a build host) or the config reports the key unset, run them directly from the worktree with the toolchain on
  `PATH`, Cargo as plain `cargo`. The fallback covers compiles and tests only; "Live Verification" routes a
  verification that starts, stops, restarts or kills a server process.
- The Rust suite is `cargo test --workspace --locked` from `rust/`. It skips the `#[ignore = "integration"]` tests;
  `dev/check-pre-land.sh` runs the static checks that CI runs before any build (`dev/check-static.sh --list`), then
  `cargo fmt --check` and the structure tests with the ignored tests included. Both cargo groups take the route above,
  and a failure to read the key other than the unset case stops the run with the config's output. `charliebot land`
  runs that script before it writes main.
- The frontend JavaScript tests are `node --test` from `web/`, as CI does.
- When `server.enable_local_work_guard` is true, the local-work guard refuses the toolchains listed in
  `dev/remote-run/README.md`.
- When the runner exits 86 or 87, end the run and report the blocker with the link it prints.
- Reproduce a load-sensitive failure by forcing interleaving.
- Gate a format check on a single-file exit code or empty diff output.

### Script Tests

- `charliebot-shell-harness` (`rust/crates/infra/shell-harness`) runs a repository shell script for real, against
  stub commands on `PATH` (`rust/README.md`, "Shell-script tests").
- A stub never starts an interpreter: stubs are shell scripts or Rust programs.

### HTTP Clients and Test Isolation

- Build a per-call HTTP client in each new low-rate HTTP consumer; patching a shared client name changes the
  shared module attribute.
- Take shared tree locks before a test's first request. Use lock-free reads after that request.

### Live Verification

- Verify changes on a synthetic `CHARLIEBOT_HOME`. A verification that starts, stops, restarts or kills a
  server process (a trial server on that home included) runs on a build host through `dev/remote-run/`.
  On a host with the charliebot CLI, the caller host keeps read-only verification (reading state, logs and
  API replies), and an unset `remote_run.hosts` refuses the run; the "Test and Verification" fallback for
  compiles and tests does not reach this class. On a host without the CLI (a build host, the execution
  endpoint itself) the command runs directly. The improve kit's serve trials are the kit's mechanism on
  the round host (`dev/improve/landing.md`), not this verification.
- A test or experiment about process parents, signals, service managers or restarts runs in its own PID
  namespace, in a throwaway user manager, or on a build host; on the live host it signals only a pid that
  the test itself started and recorded, because an orphaned process's parent is the nearest subreaper,
  which can be the user manager itself.
- Use a trial home with `charliebot-server` to test real delayed triggers, through `dev/remote-run/`.
- Copy a session directory with its CLI continuity files when staging it in another home.
- Child agents inherit the server's environment through `agent_environment` (`rust/crates/runtime/agents/src/agent_environment.rs`).
- `child_env` in `rust/crates/runtime/tasks/src/execution.rs` sets `CHARLIEBOT_HOME` in each run to the server's resolved profile home.
  It sets the variable also when the server started without it.
- Assign a fresh path to a scratch home. Delete only that path.
- Stop an isolated home's server only after every run of each test session ends and the server's child-process count is zero. A `restart_reattach` backend run outlives its server, so a zero count alone does not show that such a run has ended.
- Remove agent CLIs from `PATH` and assert that a probe launches zero child processes.

### Model-Based Checks

- Gate exit codes on mechanical answer shape. Print model judgments for a human to assess.
- Judge glossary probes against the page's declared reader model. Expect repeated probe rounds on real pages.

## Git Conventions
- Commit frequently with descriptive messages
- Format: `type(scope): description` (feat, fix, refactor, test, docs)
- Make atomic commits (one logical change per commit)
