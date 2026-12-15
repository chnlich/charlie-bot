# Remote runner

The runner compiles and tests a local tree on a build host. It syncs the tree, runs the command there, and copies the
results back to the original directory. The build host is the first host of `remote_run.hosts` that answers its check and
has the free space for a new tree, or the host that already holds the run's tree (see "Build hosts").

## Invoke

`setup.sh` installs each build host's state once: uv, Rust 1.99.0 with clippy and rustfmt, sccache, Node 24 with npm, four build slots, and `remote-exec.pl`. Each host gets the release artifacts of its own architecture, x86_64 or aarch64. With no argument it sets up every host of `remote_run.hosts` in order; a host that does not answer stops it, so setup never skips a host. With host names, it sets up only those, and each must be listed. It runs from a project directory; a project with `pyproject.toml` needs its `.venv` present, because setup installs the CPython patch release it pins. A directory without a Python project gets none.

```sh
cd <project directory>
dev/remote-run/setup.sh            # every listed host, in order
dev/remote-run/setup.sh <alias>     # one listed host
```

`run.sh` syncs and runs one command; `cargo-slot.sh` sends Cargo commands through `run.sh`. Both
run from the directory to run in:

```sh
cd <project directory>/rust
../dev/remote-run/cargo-slot.sh test --workspace --locked

cd <project directory>
dev/remote-run/run.sh node --test

cd /tmp/<any project>
~/workspace/charlie-bot/dev/remote-run/run.sh cargo test
```

## Build hosts

`remote_run.hosts` lists the build hosts in the order a run tries them. Each listed host is checked in turn. A host whose
check shows a Tailscale login link is skipped at once: ssh-guard stops that check at the link, so the run never waits on
the approval while another listed host remains. A host whose check fails any other way is skipped too. Every listed host
is checked, not only the hosts up to the first that answers, because a later host may already hold the run's tree. A down
host can add up to `REMOTE_RUN_CONNECT_TIMEOUT` (60 seconds) to a run.

The run's host is then chosen from the hosts that answered, in this order:

1. The host whose remote base already holds the run's tree (`trees/<tree name>`), whatever its free space, so an
   incremental build stays where its tree is.
2. Else the first host with at least `remote_run.min_free_gib` GiB free on the filesystem that holds its remote base. A
   host that has no remote base yet is measured at its nearest existing directory.
3. Else the first host that answered. This case waits for nothing and fails nothing: the run goes on, and its output says
   that no checked host has the floor free.

The run names its host and that host's free space on stderr, for example `remote-run: using build host <alias> (free <N>
GiB, floor <F> GiB)`. A host that answered below the floor and was not chosen gets `remote-run: skipped build host
<alias>: free <X> GiB < floor <Y> GiB`. A host that did not answer is named with its reason: a failed connectivity check,
or a Tailscale approval that is required. When no listed host answers, the run stops with exit 86 if a host asked for a
login and 87 otherwise, and names each host and its failure.

`remote_run.min_free_gib` is an integer in GiB, default 100. The default keeps one new full tree build (19 to 27 GB) from
pushing a host under the improve rounds' floor of 64,790 MiB (63.3 GiB) on the same filesystem. `0` turns the check off:
every run then takes the first host that answers, and no later host is probed for its tree, as the runner did before the
floor existed. With `ENABLE_BUILD_HOST_FAILOVER=0`, only the first listed host is checked, so the run stays on it whatever
its free space.

Every build runs under `nice -n 19` on every listed host, so other users' processes on a shared host get the CPU
first. The nice level limits CPU only, not memory or disk.

Each build host keeps its own state: its synced trees, tree-owner records, cargo slots and toolchain. A host that has not
been set up stops a run that selects it, so set up each listed host with `setup.sh` before it is first needed.

## Directory modes

Inside a git worktree, the runner syncs the whole worktree and runs the command in the directory
it was called from. In any other directory (`/tmp`, `~/scripts`, a session directory), it syncs
the current directory. Changes the command leaves behind are copied back to the original
directory in both modes.

In a git tree, the ignore filters protect the remote paths the local tree ignores, so a remote
build output survives the next upload. A directory outside git has no ignore rules: its remote
tree mirrors the directory after every upload, and remote-only files do not survive, so a remote
install or build that a later run needs is rebuilt.

## Configuration

Every host-specific value comes from the host, so no tracked file carries an address or a path
that belongs to one machine. The runner reads the CharlieBot `config.yaml` on each run, through
`charliebot config get`, so an edit to the file applies to the next run with no server restart.

| Value | Where it comes from | Meaning |
|---|---|---|
| `remote_run.hosts` | the CharlieBot `config.yaml`; no default | The ssh aliases of the build hosts, as `~/.ssh/config` names them, in the order a run tries them. `charliebot config get remote_run.hosts` prints one per line. Until the list names a host, the runner stops with exit 2 and names the key. |
| `ENABLE_BUILD_HOST_FAILOVER` | the environment; default `1` | `1` or `true` lets a run move on to the next listed host when one does not answer or is below the free-space floor. `0` or `false` keeps every run on the first listed host, which the perf benches need (see "Benches"). Any other value stops every run with exit 2. |
| `remote_run.remote_base` | the CharlieBot `config.yaml`; default `scripts/remote-run` | The runner's state directory on each build host, relative to its `$HOME`. A host with runner state installed elsewhere sets this. |
| `remote_run.min_free_gib` | the CharlieBot `config.yaml`; default `100` | The GiB of free space the filesystem holding `remote_run.remote_base` needs on a listed host before a new build tree goes there. A tree already on a listed host keeps that host. `0` turns the check off (see "Build hosts"). Read with `charliebot config get remote_run.min_free_gib`. |
| `REMOTE_RUN_CONNECT_TIMEOUT` | the environment; default `60` | The connectivity check's time limit in seconds, for tests. |
| `IMPROVE_BROWSER` | the environment; no default | The Chrome that the Node browser tests start, as a path on the build host. A run passes it to the build host when the caller sets it; unset, the build host gets none. |
| `POOR_NETWORK_CHROME` | the environment; no default | The Chrome that the poor-network bench drives, as a path on the build host (a wrapper that adds Chrome flags is one such path). A run passes it to the build host when the caller sets it, even when empty, which the bench refuses; unset, the build host's own discovery applies. |
| `REMOTE_RUN_TREE_RETENTION_DAYS` | the environment; default `3` | The number of days since the runner last synced or ran in a tree, after which the sweep removes the tree. The tree must pass the sweep's checks (see step 3). A closed task's tree does not wait for this age. A positive whole number; the dry run uses the same setting. |
| `ENABLE_HOURLY_TREE_SWEEP` | the environment; default `1` | `1` or `true` leaves the sweep out of each command's call: the hourly `remote_tree_sweep` handler runs `--sweep` instead (see "The hourly sweep"). `0` or `false` sweeps before each command, as the runner did before the hourly handler. Any other value stops every run with exit 2. |
| `server.public_url` | the CharlieBot `config.yaml`, read with `charliebot config get server.public_url` | The address a person reaches the CharlieBot server at. Exit 86 links its `/host-auth` page. It has no default; the host sets it. |

Preview the sweep without running a project command:

```sh
dev/remote-run/run.sh --dry-run
```

The output lists each selected tree with its allocated bytes, then a total count and size. Set the retention age for
one invocation with `REMOTE_RUN_TREE_RETENTION_DAYS`, for example:

```sh
REMOTE_RUN_TREE_RETENTION_DAYS=45 dev/remote-run/run.sh --dry-run
```

Run the sweep alone, as the hourly handler does. It prints how many trees it removed and kept, and syncs nothing:

```sh
dev/remote-run/run.sh --sweep
```

Print the usage without touching anything with `dev/remote-run/run.sh --help` (or `-h`). The usage prints before the
config read, the sync, the sweep and any ssh call. Any other leading `-` argument, and `--dry-run` or `--sweep` with
more arguments, exits 2 with the usage on stderr, also before those steps.

A tree name is the sync root's basename, a dash, and the first 12 hex digits of the SHA-256 of the owner record
(`host=<caller hostname>` and `root=<local absolute path>`). Two directories with one basename therefore get two trees.
A tree an earlier runner left under a bare basename is no run's name, so it cannot block a run; the sweep removes it by
age once it is clean, as before. A tree that has a run's own name but no owner record still refuses the claim, because
the runner cannot tell whose it is.

Each build host's state layout, under its `$HOME` and the remote base: `trees/<tree name>` for the
synced trees, `tree-owners/<tree name>` for `host=<caller hostname>` and `root=<local absolute path>`,
`tree-last-use/<tree name>` for the epoch second of the tree's last sync or run, `tree-owners.lock` for the lock
that serializes every owner record and tree change, `tree-locks/<tree name>.lock` for activity in each tree
(these small lock files remain after tree removal so a waiting process cannot acquire a different lock file for
the same name), `slots/` for the four
build slot locks, `slot-waits.log` for the slot wait record, `cargo/` and
`rustup/` for the toolchain,
`bin/` for uv and sccache, `node/` for Node, `python/` and `cache/` for the uv and sccache
caches, and one `remote-exec-<hash>.pl` for each `remote-exec.pl` content a run has synced. A run
executes the copy named for its own checkout's content hash.

## Module checks

A module under `dev/` may ship `dev/<module>/remote-run-check.sh` for a command it owns. Before a run's first remote call,
`dev/remote-run/module-checks.sh` runs each such check on the tree the sync would upload, with the sync root, the tree's
origin commit (empty when it has none), the run's directory relative to the sync root (`.` at the root) and the command.
The runner names no module: each check decides for itself whether the command is its own, and passes every other
command. A check that exits non-zero stops the run with exit 2,
after it prints its message. The checks come from the runner's own checkout, not from the synced tree, so an older tree
meets the current check.

Two checks run now, one for poor-network and one for remote-wake. The poor-network check refuses a `dev/poor-network/run.sh` whose tree's `lock.sh` lacks the run
lock, which `e9ba1d6535` added, and it names that tree's commit and that commit. It reads `lock.sh` from the sync root,
which the upload copies unchanged, so a `lock.sh` that cannot be read stops the run. Both checks refuse a bench run that does not pin the run to the first listed host (see "Benches").

A check runs only in the runner that carries it. A run through an older checkout's own `dev/remote-run/run.sh` has no
check, so start a run of a tree that predates `e9ba1d6535` with the runner of a current checkout, such as
`~/workspace/charlie-bot/dev/remote-run/run.sh`.

## What one run does

Before step 1, the module checks run; a run they refuse makes no remote call.

1. The build host: a check of each listed host in order, `ssh <host> true`, limited to 60 seconds. With the floor on (the
   default), the check is a free-space probe in the same call. The run's host is chosen as "Build hosts" describes (see
   also "Exit codes").
2. Preflights: the build host has node, npm, cargo, uv, rsync, git, flock, nice, perl, base64, sha256sum,
   mktemp, and rustc; a project with `pyproject.toml` has a matching CPython patch release on the build host.
3. The sweep, which covers every listed host (only the first, with `ENABLE_BUILD_HOST_FAILOVER=0`). It runs before a command, and before step 1, only when
   `ENABLE_HOURLY_TREE_SWEEP` is 0; `--dry-run` and `--sweep` run it alone (see "The hourly sweep"). Current-format records are considered only when their caller hostname matches this machine.
   A tree whose current record names a local root that is gone takes the gone-root removal at once. Every other tree
   is removed once its last use is `REMOTE_RUN_TREE_RETENTION_DAYS` days old: a tree whose local root is live, a
   path-only legacy record (which proves no owner, so it never takes the gone-root removal), or no record at all.
   A tree whose current record names a live local root that `charliebot closed-task-roots` lists takes the same
   gone-root removal at once, without waiting for its age. A root is listed when every session that ran in it is
   closed, by the store's task state. Both immediate-removal cases keep a tree with any untracked or uncommitted entry
   that has no identical copy in the local root, matched by content hash; a gone root cannot supply a matching copy.
   An uncheckable entry or a change to the listing before removal also keeps the tree. The sweep logs each kept tree and
   its reason. Git-ignored entries are not checked, so they go with the tree. A failed read of the closed roots stops
   the run before any removal, dry runs included.
   A tree's last use is the epoch second in its `tree-last-use` record. The sync writes that record at its claim,
   and a run writes it at its start and its end. A tree without the record takes its newest entry's modification
   time once, and a real sweep saves that time as the record, so later sweeps read the record and do not walk the
   tree. The sync reads every last-use record in one call and keeps a live-root tree whose record is younger than the
   retention age without a build-host call; every other tree gets its own sweep call. A record whose tree is
   missing is dropped. Before any removal, the sweep checks the tree's activity lock,
   then every live process whose cwd, executable, open fd or command line is inside or names the tree. A held lock
   or such a process keeps the tree. Dirty applies only to a tree that has `.git`. Runner trees are uploaded
   without `.git`, so their source of truth is the local worktree. The sync then creates a synthetic repository in
   each tree for release tests that read history, and the dirty check reads that repository. It therefore reports
   changes that a run made after the last sync, and the next sync commits them. The sweep never stops a process. `--dry-run` runs the
   same checks and prints the same selection with each tree's allocated bytes, and it deletes no tree, record or
   last-use file. `--sweep` runs the same checks and removals, and then prints `sweep: removed N trees, kept M trees`.
4. The pre-sync check and claim: before a sync replaces an owned tree, `remote-exec.pl` checks its activity lock and
   every live process whose cwd, executable, open fd or command line is inside or names the tree. A held lock or a
   matching process keeps the tree and fails the run; sync never stops a process. The claim then writes the tree's
   owner record and creates the tree under the owner lock, and writes the tree's last-use record under its activity
   lock. A claim whose tree cannot be created removes its record again, so a record and a tree are written together
   and a record outlives an interrupted claim only until the next sweep drops it.
5. The upload: rsync with the tree's `.gitignore` as filters, excluding `.git`, `.venv`,
   `__pycache__`, and `rust/target`. A remote path the local tree ignores is protected from the
   sync's delete. After a cargo upload, the local `rust/target` is deleted: the build host owns
   the build outputs.
6. The remote preparation, before the command:
   - a synthetic git commit with an `origin/main` ref in the synced tree, refreshed after every
     upload, so tests that read git history pass;
   - a run that names `origin/main` among its arguments (`base-commit.sh`): `origin/main` names the caller's merge base
     with its `origin/main`, the upload is a commit on top of it, and the base tree's objects are sent to the tree once.
     A base-relative check such as `dev/check-key-file-growth.sh origin/main` then diffs against the real base. The
     caller's merge base must exist, or the run stops with exit 2. A run that names no `origin/main` keeps `origin/main`
     at HEAD;
   - the caller's origin, in the synced repository's git config: `remote-run.originCommit` is the caller's HEAD
     commit and `remote-run.originTree` its tree id, both read from the caller's worktree at upload. A sync from a
     directory outside git, or from a worktree with no commit, clears both keys. The synthetic commit is not the
     origin: a consumer that names the synced source reads these keys, not `HEAD`;
   - a short `TMPDIR` on the `/dev/shm` tmpfs, so release trial socket paths fit the trial's
     `sun_path` preflight and a test's fsync does not wait on the build host's disk;
   - `node_modules`, when the tree has a `package-lock.json` and no `node_modules`;
   - a `rust-toolchain.toml`'s channel with its components and targets when the channel is
     missing, and its targets otherwise;
   - the environment: the runner's cargo, uv, and node first, then `~/.local/go/bin`,
     `~/.pixi/bin`, and `~/.local/bin`.
7. The command: cargo and cargo-capable uv commands take one of four build slots, get sccache and
   `CARGO_BUILD_JOBS=4`, and log their slot wait to `slot-waits.log`; every command runs under
   `nice -n 19`.
8. The copy-back: rsync of the command's changes to the original directory. Its failure is printed, and the run's
   status follows the Exit codes table.

`remote-exec.pl` makes itself a child subreaper on the build host, so daemons the command starts,
tmux servers included, are adopted instead of reparented away. It stops every descendant when the
command exits or receives a signal, and treats a closed SSH output channel as a caller disconnect.
Stopping sends SIGTERM, then SIGKILL two seconds later; any process still alive after eight seconds
is named in the error output. Its pre-sync check and sweep both keep a tree whose activity lock or any process cwd,
executable, open fd or command line uses it. Neither stops a process. Its TMPDIR directories under `/dev/shm`
carry the owning process id and start time, and a later run reclaims the ones no process holds.

## Benches

The perf benches hold the bench lock of the first listed host, so their runs must not move to another host.
`dev/poor-network/run.sh` and `dev/remote-wake/run.sh` run with `ENABLE_BUILD_HOST_FAILOVER=0`, and their module checks
refuse a run without it. `dev/opening-coldread/run.sh` runs with it too, because its ssh, scp and rsync staging must reach
the host that runs the command. The improve rounds run their checks on the improve host itself, without the runner, so this
list does not reach them (`dev/improve/landing.md`, Step 4).

## The hourly sweep

By default a command's call does not sweep. The sweep runs hourly instead, as the CharlieBot scheduled task
`remote-tree-sweep` (cron `17 * * * *`, handler `remote_tree_sweep`). The handler is in
`rust/crates/features/cron/src/remote_tree_sweep.rs`: it runs `dev/remote-run/run.sh --sweep` in the charlie-bot
checkout with the server's `CHARLIEBOT_HOME`. The task's file is in the host's `config.d/cron.d/`, not in this
repository.

- A successful sweep records its summary and its time in the task's `handler_result` line, in the session the task
  is bound to. A failed sweep records the fire as failed and turns that session red. Its record carries the exit code
  and the last stderr lines, so a Tailscale login link (exit 86) or a failed check (exit 87) shows there.
- A sweep that runs past 600 seconds is stopped: the handler kills run.sh's process group, which holds run.sh and the
  ssh processes it started, and records the fire as failed with `exceeded 600 seconds, stopped run.sh`. The connectivity check
  runs under `timeout` in a group of its own; that group ends at its own 60-second limit, at most 65 seconds later.
- The sweep covers every listed host. A host that does not answer is named and skipped, the other hosts are still swept,
  and the sweep then exits 86 or 87, so the fire is recorded as failed.
- A tree that is due for removal waits for the next full hour, where a call used to remove it. The sweep runs only
  while the server and its scheduler run: a stopped server records no sweep and turns no session red.

## Exit codes

| Code | Meaning |
|---|---|
| command's own code | A listed build host answered; the exit code comes back unchanged, 255 included. A failed copy-back of the command's changes does not replace a non-zero code: the copy-back failure is printed and the command's code comes back. A command that succeeded takes the copy-back's status. |
| 2 | The runner refused the run because an argument, configuration, ownership, process inspection, module, pre-sync or removal check failed. It also replaces the command's code, whatever that code was, when a process the command left behind outlives the stop wait. |
| 86 | No listed build host answered, and at least one showed a Tailscale login link. ssh-guard stopped that check at the link, so the run did not wait. The runner prints a stop text that tells the agent to end the run and report the blocker, with the full `/host-auth` page URL, and names each host and its failure. |
| 87 | No listed build host answered, and none showed a login link: each failed its check, or ran past its 60-second limit. The runner tells the agent to end the run and report the blocker without retrying; it prints no `/host-auth` URL and names each host and its failure. |

## Refused toolchains

When `server.enable_local_work_guard` is true, the agent environment refuses a direct local run of every toolchain
this list names. C and C++ compilers have one scoped local exception for prescreen runs, documented in
`dev/local-work-guard/README.md`; that entry point keeps every other guard refusal active. This list is the single
home of the refused toolchains.

- cargo and rustc
- pytest in all its entry forms: `pytest`, `python -m pytest`, `uv run pytest`, `.venv/bin/pytest`
- `python -m unittest`
- `node --test`, `npm test`, `npm run build`
- make
- `go build`, `go test`, `go run`
- cc, gcc, g++, c++

Pixi tasks are covered through the tools they call.
