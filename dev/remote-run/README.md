# Remote runner

The runner compiles and tests a local tree on a build host, and runs there the verifications that start, stop,
restart or kill a server process: `AGENTS.md` "Live Verification" routes that class here so a server never
starts or dies on the caller host. It syncs the tree, runs the command there, and copies the results back to
the original directory. Before a command that needs room starts, its build host removes its least recently used
build directories until the free space reaches `remote_run.min_free_gib` plus the growth of running builds; a host that
stays short hands the run to the next listed host (see "Build hosts").

`dev/readme-screenshots/capture.sh` starts its trial server only inside this runner's execution environment or on a
CLI-less build host: the script refuses a direct run on a host with the charliebot CLI.

## Invoke

`setup.sh` installs each build host's state once: uv, Rust 1.99.0 with clippy and rustfmt, sccache, Node 24 with npm, four build slots, and `remote-exec.pl` with its modules. Each host gets the release artifacts of its own architecture, x86_64 or aarch64. With no argument it sets up every host of `remote_run.hosts` in order; a host that does not answer stops it, so setup never skips a host. With host names, it sets up only those, and each must be listed. It runs from a project directory; a project with `pyproject.toml` needs its `.venv` present, because setup installs the CPython patch release it pins. A directory without a Python project gets none.

```sh
cd <project directory>
dev/remote-run/setup.sh            # every listed host, in order
dev/remote-run/setup.sh <alias>     # one listed host
```

`run.sh` syncs and runs one command; `cargo-slot.sh` sends Cargo commands through `run.sh`. Both
run from the directory to run in. In a git checkout with `rust/Cargo.toml`, `cargo-slot.sh` also takes a call from a
directory with no `Cargo.toml` in it or above it, such as the checkout root, and runs it in `rust/`, unless the call
names `--manifest-path`:

```sh
cd <project directory>/rust
../dev/remote-run/cargo-slot.sh test --workspace --locked

cd <project directory>
dev/remote-run/run.sh node --test

cd /tmp/<any project>
~/workspace/charlie-bot/dev/remote-run/run.sh cargo test
```

## Build hosts

`remote_run.hosts` lists the build hosts in the order a run tries them. Each listed host removes its own build
directories when it needs room (see "Cleaning"). Each listed host is checked in turn. A host whose check shows a Tailscale login link
is skipped at once: ssh-guard stops that check at the link, so the run never waits on the approval while another listed
host remains. A host whose check fails any other way is skipped too. Every listed host is checked, not only the hosts up
to the first that answers, because a later host may already hold the run's tree. A down host can add up to
`REMOTE_RUN_CONNECT_TIMEOUT` (60 seconds) to a run.

A run that needs a scope from the user service manager, which a module check reports (see "Module checks"), takes only a
host whose runs are not put in a PID namespace (step 7 of "What one run does"). Before the other rules, each answering
host gets the runner's `remote-exec.pl` and answers which protection a run takes there. A namespaced host is skipped with
that reason, and the rules of this section choose among the rest. A pinned run on such a host is refused before the sync
and names the other hosts that can take it. No other run makes this call.

A command needs room on its build host when one of its words contains `cargo`, because its build writes the target
directories. A host has room when the filesystem that holds its remote base has `remote_run.min_free_gib` GiB free plus
120 GiB for the growth of running builds (30 GiB for each of the four build slots, see "Cleaning"). A
command without cargo needs no room: it goes to the host where its tree was used last, else to the first listed host
that answers, with no room check and no cleaning, also when that host is below the floor. The printed line names the
host and says that no room check ran. A sweep that runs before each command (`ENABLE_HOURLY_TREE_SWEEP=0`) still
removes trees as step 3 of "What one run does" describes.

A command that takes a build slot goes to the host that the rules of this section pick when that host has a free slot.
These commands take one: cargo other than `cargo fmt`, `uv run`, `uv sync`, and a command with a `--cargo-build` word.
When all its slots are held, the run goes to the next host, in the same order, that answers, has room and has a free
slot, and one line names the move and its reason. When no host has a free slot, the other rules stand. A pinned run, a
bench run, `run.sh --pick-host` and a run that needs the user service manager keep their host. The probe reads the number
of free slots from `/proc/locks` and takes none, so two runs that read the same free slot may both go there. A host whose
answer has no readable count counts as unknown and is not passed over.

A command that needs room also wants 25,000 MiB of `MemAvailable` on its host; the probe that reads the tree's last use
reads it too. A host below it is passed over, with a line that names the host, the measured MiB and the floor and with no
build directory removed there, for a host that has both the memory and the disk floor. Memory only chooses between hosts:
when no answering host has both, the hosts that were passed over are tried by the disk rule alone, one line says so, and
memory never ends a run with 86 or 87. A pinned run (failover off) and a bench run stay on their host and report low
memory there. A host whose answer has no readable value counts as unknown: one line says so, and it is not passed over.
The memory floor has no setting, and `remote_run.min_free_gib: 0` leaves it on.

For a command that needs room, the run tries the answering hosts in this order: the host where the run's tree was used last
(`tree-last-use`), or the first listed host when no host has the tree; then the other answering hosts in their listed
order. A host that has no remote base yet is measured at its nearest existing directory. The tried host removes its own
build directories until it has room (see "Cleaning"). If it has room, the run goes there; if not, the next host is tried.

The table's first row is the slot rule, for a command that takes a slot. Its next five rows are the disk rule, for
hosts that have the memory.

| Tried first | Result there | Next host tried | Outcome |
| --- | --- | --- | --- |
| The tree's host, or the first listed host | All build slots held, another host has a free one | the hosts with a free slot, in order | the run goes to the first of them with room |
| The tree's host, or the first listed host | Has room, or gets it by cleaning | none | the run goes there |
| Any host | Still short after cleaning | the next answering host | that host cleans to its level, and the run goes there if it gets room |
| Every host | Short, not answering, or waiting for a login | none left | the run stops: 86 when a host waits for a login, otherwise 87 |
| A host short of memory | Passed over, nothing removed | the next answering host | the run goes to the next host with both floors |
| No host with both floors | Short of memory or disk | the passed-over hosts, by the disk rule | the first with the disk floor takes the run |

A run with failover off is pinned, so it goes to one host alone: `ENABLE_BUILD_HOST_FAILOVER=0` alone keeps it on the first
listed host, and `REMOTE_RUN_BUILD_HOST=<listed alias>` with `ENABLE_BUILD_HOST_FAILOVER=0`, both together, keeps it on that
alias. `REMOTE_RUN_BUILD_HOST` alone only puts that host first in the order; with failover on, the run still goes to the host
the table above picks. A pinned host is cleaned to its level, and the run goes there or is refused, and the table's rows
do not apply. A refused pinned run does not move itself, because moving one run of a
base/head timing pair would split the pair. It checks each other listed host the way a run checks a host, cleaning
included, so the named host has room for the rerun. Each such host that has room is named on
its own line with the pin to set, `REMOTE_RUN_BUILD_HOST=<alias> ENABLE_BUILD_HOST_FAILOVER=0`, and the run exits 87 without
the stop text; the caller reruns the command on that host. When no other listed host has the floor, the run stops with the
stop text. A bench run (see "Benches") is the exception: it names no other host, and its refusal gets the stop text.

`run.sh --pick-host [PATH]` prints one host by the same room rule, for a caller that must pin every later step to one host
(the gate `dev/opening-coldread/run.sh` does). It tries the listed hosts in their listed order, not the order of
`tree-last-use`: the first host that answers, has the executable file PATH when one is given, and has room after its
cleaning is printed. The memory rule above applies to it too. A host without the file is skipped with the file named, and a short host is skipped with its free
space and the floor. PATH is a path the host's shell expands, such as `~/.local/bin/claude`. When no host qualifies, it
stops with exit 86 or 87 and names each host with its reason. With `REMOTE_RUN_BUILD_HOST` set it prints that host without a
check. It runs no command, no sweep and no sync; a short tried host is cleaned as for a run that needs room:

```sh
dev/remote-run/run.sh --pick-host ~/.local/bin/claude
```

The run names its host and that host's free space on stderr, for example `remote-run: using build host <alias> (free <N>
GiB, floor <F> GiB)`. A tried host that was short is named with its reason, for example `remote-run: skipped build host
<alias>: free <X> GiB < floor <Y> GiB + 120 GiB for running builds, no build directory left to remove (<n> in use, <m>
used in the last 10 minutes), cleaned <G> GiB in <k> build directories`, or `..., a bench holds the bench lock, so no
build directory was removed past it, cleaned ...`. A host that did not answer
is named with its reason: a failed connectivity check, or a Tailscale approval that is required. When no listed host
answers or has the floor free, the run stops and prints each host's reason on one line. It exits 86 if a host asked for a
login and 87 otherwise, and prints the stop text `remote-run: End this run and report the blocker to the user. Do not
retry the command.`; the 86 stop also prints the `/host-auth` page. A pinned run that names another host for its rerun
exits 87 without this stop text.

`remote_run.min_free_gib` is an integer in GiB. The repository default is 100; each host sets its own value in its
host configuration. `0` turns the disk steps off: no cleaning and no room check. A command without cargo then takes the first
host that answers, and a command with cargo takes the first host that has the memory, else the first that answers. With `ENABLE_BUILD_HOST_FAILOVER=0`, the run stays on the first listed host, or on the host that
`REMOTE_RUN_BUILD_HOST` names, whatever its free space. The other listed hosts are checked only to name a rerun when that
run is refused, and a bench run names none (see "Build hosts" and "Benches").

## Cleaning

Every listed host cleans itself: for a command that needs room that tries it, and in the hourly sweep. The cleaner removes
only a tree's build directories: `rust/target`, `web/target`, and `target` at the tree's root, where a cargo workspace at
the root builds. It never removes a tree's sources or the tree itself. (Until 2026-12, only the first listed host removed
any: the second host then had about 45 TiB free.)

The level it cleans to is `remote_run.min_free_gib` plus 30 GiB for each of the four build slots, so the free space
stays at or above the floor while builds grow. The 30 GiB is a constant in `remote-exec.room.pl`, whose comment gives the
measurement. The reserve counts every slot, not the held ones, because builds that start together each check before any
of them holds a slot.

The build directories of a finished tree (its task is closed or its local root is gone) go in the next hourly sweep,
whatever the free space, also when the sweep keeps the tree for its uncommitted entries. A reopened task builds them
again from empty. Then the least recently used directories go until the host reaches its level.

A directory goes only when every check below holds. The checks run again under the owner lock just before each removal,
so a build that claims its tree in the meantime keeps it. The tree sweep (step 3 of "What one run does") is a separate
pass: it removes whole trees under its own selection:

- the directory is not a symlink, and a root `target` also holds cargo's marker file `CACHEDIR.TAG` as a regular file, not
  a symlink, so a directory of that name that holds a repository's sources keeps its files;
- the tree's owner record is in the current format and names this caller host, so a record of another host, or a record
  in the old path-only format, keeps its tree;
- the tree is not the run's own tree (a dry run does not know the run's tree, so its listing can name it);
- the tree was last used more than 10 minutes ago;
- its activity lock is free, and no live process has the tree as its working directory, executable, open file or command
  line.

Each removal holds the host's bench lock (`dev/poor-network/lock.sh`), so it never runs beside a timed bench step, and a
bench step that starts meanwhile waits for it. A cleaning request waits at most 120 seconds for that lock, then stops
removing. Another cleaner's removal is no bench: a request waits for it as it waits for the tree owner lock. The tree
sweep does not wait: a tree it would remove while a bench holds the lock stays for the next sweep.

The removals go one directory at a time: the finished trees' first, then the least recently used, which stop as soon as the
free space reaches the level.
Every removal, and each cleaning pass's end, appends a row to `build-dirs.log` in the host's remote base. Its columns are
the UTC time, the event, the path, the size in MiB and the free space in MiB after the event. The events are `delete` (a
removed directory, with its path `<tree>/rust/target`, `<tree>/web/target` or `<tree>/target`), `enough` (the level is
free) and `short` (the level is still not free). The path of `enough` and `short` is the run's tree name, or `-` for a
sweep, and their size is `-`.

A removal holds the tree's activity lock until it ends, so a command for that tree waits for the lock and runs after the
removal. A build that claims its tree after the cleaner selected it keeps the build directory: the cleaner reads the
tree's last use again under the owner lock, and a tree used within 10 minutes is kept. A cleaning pass starts only for a
command that needs room (see "Build hosts"); a command without cargo starts none.

Delete-mode requests that name the same own tree take turns on the build host: each holds a lock keyed by that tree's
name, taken before its first free-space read and held until its pass ends, so a request that waited decides from a
fresh reading — `enough` with `removed=0` when the earlier pass already reached the level. Requests for different own
trees, dry-run requests, and requests whose own tree is `-` are not serialized by it.

`run.sh --dry-run` lists for each listed host the directories it would remove, each as `would-delete <tree>/<directory>
<MiB> MiB`, and then the summary `make-room: <enough|short> free_kib=<KiB> removed=<n> in_use=<n> recent=<n> cut=<0|1>
lock=<0|1> reserve_kib=<KiB> bench=<0|1> freed_kib=<KiB>`, whose free space is the projected one, whose `cut=1` means the budget ended
the removals, and whose `lock=1` means the tree owner lock stayed held to the budget (which sets `cut=1` too). It removes
nothing and writes no row to the log. A finished tree that the dry run would also remove whole appears in both lists.

Every build runs under `nice -n 19` on every listed host, so other users' processes on a shared host get the CPU
first. The nice level limits CPU only, not memory or disk. Every process that a command run starts, the preparation
steps and its sccache server included, also has `oom_score_adj` 500, so a host that runs out of memory ends them before
the account's service manager (100). The runner's own process keeps its value and still stops the command and removes
its temporary directory. A command whose value cannot be raised does not start.

Each command run also has its own memory limit of 20 GiB, one constant in `remote-exec.limit.pl` that no setting
changes. All processes that the runner starts for the command share it: the preparation steps, the command, its sccache
server and everything they start, plus the tmpfs files they write, `TMPDIR` among them. Swap does not extend it. The
runner's own process is outside it, and so is a process that the command or a test starts through the user service
manager (`systemd-run`, a user unit). In the PID namespace of step 7, every process of the namespace is under the limit.
When the kernel ends a process of the run because of the limit, it ends all of
them, the runner removes `TMPDIR`, one stderr line says that the run reached its memory limit, and the run exits 137.
The runner gets the limit from a transient scope of the account's user service manager, so a build host needs
`systemd-run --user` with the memory controller delegated. A run whose limit cannot be set does not start, and the
message names the failed step.

Each build host keeps its own state: its synced trees, tree-owner records, cargo slots and toolchain. A host that has not
been set up stops a run that selects it, so set up each listed host with `setup.sh` before it is first needed.

## Directory modes

Inside a git worktree, the runner syncs the whole worktree and runs the command in the directory
it was called from. In any other directory (`/tmp`, `~/scripts`, a session directory), it syncs
the current directory. Changes the command leaves behind are copied back to the original
directory in both modes.

In a git tree, git decides what the sync carries: every tracked file is sent, whatever the ignore
rules say, and so is every untracked file that git does not ignore. An untracked ignored file stays
out in both directions, and a remote one survives the next upload, so a remote build output is kept.
A `.gitignore` that only the build host has, such as the one a tool writes into its cache directory,
holds back the paths it ignores that the local tree lacks.
A directory outside git has rsync read its `.gitignore` files as filters; without one, its remote
tree mirrors the directory after every upload, and remote-only files do not survive, so a remote
install or build that a later run needs is rebuilt.

## Configuration

Every host-specific value comes from the host, so no tracked file carries an address or a path
that belongs to one machine. The runner reads the CharlieBot host configuration on each run, through
`charliebot config get`, so an edit to the file applies to the next run with no server restart.

| Value | Where it comes from | Meaning |
|---|---|---|
| `remote_run.hosts` | the host configuration; no default | The ssh aliases of the build hosts, as `~/.ssh/config` names them, in the order a run tries them. `charliebot config get remote_run.hosts` prints one per line. Until the list names a host, the runner stops with exit 2 and names the key. |
| `ENABLE_BUILD_HOST_FAILOVER` | the environment; default `1` | `1` or `true` lets a run move on to the next listed host when one does not answer or is below the free-space floor. `0` or `false` keeps every run on its pinned host: a pin needs it (see "Build hosts"), and the perf benches need it with `REMOTE_RUN_BUILD_HOST` (see "Benches"). Any other value stops every run with exit 2. |
| `REMOTE_RUN_BUILD_HOST` | the environment; default unset | A listed host that the run's first step uses in place of the first listed host. With `ENABLE_BUILD_HOST_FAILOVER=0` as well, it is the host the run goes to (the pin, see "Build hosts"); alone it does not pin. A name that `remote_run.hosts` does not list stops every run with exit 2. `dev/opening-coldread/run.sh` takes the host of its runs from `run.sh --pick-host ~/.local/bin/claude`, which prints this name when it is set, and otherwise the first listed host that answers, has that claude file and has the floor free (see "Build hosts"); the gate then exports this name for its later steps. |
| `remote_run.remote_base` | the host configuration; default `scripts/remote-run` | The runner's state directory on each build host, relative to its `$HOME`. A host with runner state installed elsewhere sets this. |
| `remote_run.min_free_gib` | the host configuration; default `100` (the repository default) | The GiB of free space the filesystem holding `remote_run.remote_base` needs on a build host before a command that needs room runs there, on top of the 120 GiB for running builds. A tried host removes build directories to reach that level (see "Cleaning"). `0` turns the disk steps off (see "Build hosts"). Read with `charliebot config get remote_run.min_free_gib`. |
| `REMOTE_RUN_CONNECT_TIMEOUT` | the environment; default `60` | The connectivity check's time limit in seconds, for tests. |
| `IMPROVE_BROWSER` | the environment; no default | The Chrome that the Node browser tests start, as a path on the build host. A run passes it to the build host when the caller sets it; unset, the build host gets none. |
| `POOR_NETWORK_CHROME` | the environment; no default | The Chrome that the poor-network bench drives, as a path on the build host (a wrapper that adds Chrome flags is one such path). A run passes it to the build host when the caller sets it, even when empty, which the bench refuses; unset, the build host's own discovery applies. |
| `CHARLIEBOT_TEST_CHROME_BIN` | the environment, else the build host; no default | The headless Chrome that the web browser tests (`web/tests`) and the Rust integration tests start, as a path on the build host. A run passes a value the caller sets to the build host by value, even when empty, which the tests refuse. Unset, the build host resolves its own: the newest executable `~/.cache/ms-playwright/chromium-*/chrome-linux*/chrome`, the layout Playwright installs. A host with no such build gets no value, and its browser tests stop at their first launch and name the variable. |
| `REMOTE_RUN_TREE_RETENTION_DAYS` | the environment; default `3` | The number of days since the runner last synced or ran in a tree, after which the sweep removes the tree. The tree must pass the sweep's checks (see step 3). A closed task's tree does not wait for this age. A positive whole number; the dry run uses the same setting. |
| `ENABLE_HOURLY_TREE_SWEEP` | the environment; default `1` | `1` or `true` leaves the sweep out of each command's call: the hourly `remote_tree_sweep` handler runs `--sweep` instead (see "The hourly sweep"). `0` or `false` sweeps before each command, as the runner did before the hourly handler; that sweep cleans only for a command that needs room. Any other value stops every run with exit 2. |
| `server.public_url` | the host configuration, read with `charliebot config get server.public_url` | The address a person reaches the CharlieBot server at. Exit 86 links its `/host-auth` page. It has no default; the host sets it. |

The web browser tests need a headless Chrome on the build host, and `setup.sh` does not install one. A host that holds a
Playwright Chromium under its home (`npx playwright install chromium`, run as the build host's user) needs nothing more:
the runner finds it, and `dev/remote-run/run.sh node --test` from `web/` runs the whole web suite there with no variable
set. The runner reads only the Playwright cache, not a snap or system Chromium, whose DevTools pipe resets under the web
tests.

Preview the sweep without running a project command:

```sh
dev/remote-run/run.sh --dry-run
```

The output lists, for each host, each selected tree with its allocated bytes, a total count and size, and the build
directories the host would remove (see "Cleaning"). Nothing is deleted. Set the retention age for one invocation with
`REMOTE_RUN_TREE_RETENTION_DAYS`, for example:

```sh
REMOTE_RUN_TREE_RETENTION_DAYS=45 dev/remote-run/run.sh --dry-run
```

Run the sweep alone, as the hourly handler does. It prints its result line (see "The hourly sweep") and syncs nothing:

```sh
dev/remote-run/run.sh --sweep
```

Print the usage without touching anything with `dev/remote-run/run.sh --help` (or `-h`). The usage prints before the
config read, the sync, the sweep and any ssh call. Any other leading `-` argument, and `--dry-run`, `--sweep` or
`--pick-host` with more than one PATH argument, exits 2 with the usage on stderr, also before those steps.

A tree name is the sync root's basename, a dash, and the first 12 hex digits of the SHA-256 of the owner record
(`host=<caller hostname>` and `root=<local absolute path>`). Two directories with one basename therefore get two trees.
A tree an earlier runner left under a bare basename is no run's name, so it cannot block a run; the sweep removes it by
age once it is clean, as before. A tree that has a run's own name but no owner record still refuses the claim, because
the runner cannot tell whose it is.

Each build host's state layout, under its `$HOME` and the remote base: `trees/<tree name>` for the
synced trees, `tree-owners/<tree name>` for `host=<caller hostname>` and `root=<local absolute path>` (its modification
time is the sweep's order key, see "The hourly sweep"),
`tree-last-use/<tree name>` for the epoch second of the tree's last sync or run, `tree-owners.lock` for the lock
that serializes every owner record and tree change, `tree-locks/<tree name>.lock` for activity in each tree
(these small lock files remain after tree removal so a waiting process cannot acquire a different lock file for
the same name), `make-room-locks/<own tree name>.lock` for the lock that serializes same-tree make-room requests
(kept once created for the same reason), `slots/` for the four
build slot locks, `slot-waits.log` for the slot wait record, `build-dirs.log` for the cleaning log (see "Cleaning"),
`cargo/` and `rustup/` for the toolchain,
`bin/` for uv and sccache, `node/` for Node, `python/` and `cache/` for the uv and sccache
caches, and one `remote-exec-<hash>.pl` with its `.room.pl`, `.sweep.pl`, `.namespace.pl` and `.limit.pl` modules for
each set of runner programs a run has synced. A run executes the copy named for its own checkout's content hash.

Every path that takes both locks takes `tree-owners.lock` first and a tree's activity lock after it: the claim, the
cleaning and the sweep. The claim takes the activity lock without waiting, so a claim on a tree that a command holds
exits 2 with `build host tree <name>: its activity lock is held` and writes no owner record. A command's own run waits
for its activity lock, as before.

The hourly sweep's waits on `tree-owners.lock` end at the budget of the call that waits: its batch, and its cleaning
request, which takes the lock to read the owner records and again before each removal. Its listing takes no owner lock.
A tree whose batch wait reaches the call's deadline is not changed and counts in `not reached`, and the call stops
there. A cleaning request whose wait reaches its deadline stops too. The first such stop of a sweep prints
`sweep: build host <host>: the tree owner lock stayed held past the sweep budget, so the sweep stopped there` on stderr,
and the result line names the host (see "The hourly sweep"). A command's own claim, sync and cleaning keep their
unbounded wait on the lock.

## Module checks

A module under `dev/` may ship `dev/<module>/remote-run-check.sh` for a command it owns. Before a run's first remote call,
`dev/remote-run/module-checks.sh` runs each such check on the tree the sync would upload, with the sync root, the tree's
origin commit (empty when it has none), the run's directory relative to the sync root (`.` at the root) and the command.
The runner names no module: each check decides for itself whether the command is its own, and passes every other
command. A check that exits 0 lets the run go on. A check that exits 3 lets it go on too, and marks the run as holding its
build host's bench lock, so a refusal of that run names no other host (see "Benches"). A check that exits 4 lets it go on
and reports that the command needs a scope from the user service manager (see "Build hosts"). A check that exits with any
other status stops the run with exit 2, after it prints its message. The checks come from the runner's own checkout, not from
the synced tree, so an older tree meets the current check.

Three checks run now: poor-network, remote-wake and improve. The improve check exits 4 for a cargo test run that includes
the ignored `improve_remote` tests and for `dev/improve/round-memory.test.sh`; its header gives the rule. The poor-network check refuses a `dev/poor-network/run.sh` whose tree's `lock.sh` lacks the run
lock, which `e9ba1d6535` added, and it names that tree's commit and that commit. It reads `lock.sh` from the sync root,
which the upload copies unchanged, so a `lock.sh` that cannot be read stops the run. The poor-network and remote-wake checks refuse a bench run that does not pin the run to a named host (see "Benches").

A check runs only in the runner that carries it. A run through an older checkout's own `dev/remote-run/run.sh` has no
check, so start a run of a tree that predates `e9ba1d6535` with the runner of a current checkout, such as
`~/workspace/charlie-bot/dev/remote-run/run.sh`.

## What one run does

Before step 1, the module checks run; a run they refuse makes no remote call.

1. The build host: a check of each listed host in order, `ssh <host> true`, limited to 60 seconds. With the floor on (the
   default), the check is a probe in the same call that reads the tree's last use; the free space is read by the room call
   of a run that needs room. The run's host is chosen as "Build hosts" describes, and the chosen host is cleaned to its
   level first when it needs room (see also "Exit codes").
2. Preflights: the build host has node, npm, cargo, uv, rsync, git, flock, nice, perl, base64, sha256sum,
   mktemp, and rustc; a project with `pyproject.toml` has a matching CPython patch release on the build host.
3. The sweep, which covers every listed host (only the first, with `ENABLE_BUILD_HOST_FAILOVER=0`). It runs before a command, and before step 1, only when
   `ENABLE_HOURLY_TREE_SWEEP` is 0; `--dry-run` and `--sweep` run it alone (see "The hourly sweep"). The cleaning pass after it runs only for `--sweep`,
   `--dry-run`, and a command that needs room (see "Build hosts"). Current-format records are considered only when their caller hostname matches this machine.
   A tree whose current record names a local root that is gone takes the gone-root removal at once. Every other tree
   is removed once its last use is `REMOTE_RUN_TREE_RETENTION_DAYS` days old: a tree whose local root is live, a
   path-only legacy record (which proves no owner, so it never takes the gone-root removal), or no record at all.
   A tree whose current record names a live local root that `charliebot closed-task-roots` lists takes the same
   gone-root removal at once, without waiting for its age. A root is listed when every session that ran in it is
   closed, by the store's task state. Both immediate-removal cases keep a tree with any untracked or uncommitted entry
   that has no identical copy in the local root, matched by content hash. A gone root supplies no copy, so for a tree whose
   local root is gone the listing only tells whether such an entry exists, and no file is hashed.
   An uncheckable entry or a change to the listing before removal also keeps the tree. The sweep logs each kept tree and
   its reason. Git-ignored entries are not checked, so they go with the tree. A failed read of the closed roots stops
   the run before any removal, dry runs included. A read that reaches its limit is cut short instead: no tree is removed
   as closed in that run, and the sweep still applies its other rules and makes room (see "The hourly sweep").
   A tree's last use is the epoch second in its `tree-last-use` record. The sync writes that record at its claim,
   and a run writes it at its start and its end. A tree without the record takes its newest entry's modification
   time once, and a real sweep saves that time as the record, so later sweeps read the record and do not walk the
   tree. The sync reads every last-use record in one call and keeps a live-root tree whose record is younger than the
   retention age without a build-host call; every other tree goes to the host's one batch call. A record whose tree is
   missing is dropped. Before any removal, the sweep checks the tree's activity lock,
   then every live process whose cwd, executable, open fd or command line is inside or names the tree. A held lock
   or such a process keeps the tree. Dirty applies only to a tree that has `.git`. Runner trees are uploaded
   without `.git`, so their source of truth is the local worktree. The sync then creates a synthetic repository in
   each tree for release tests that read history, and the dirty check reads that repository. It therefore reports
   changes that a run made after the last sync, and the next sync commits them. The sweep never stops a process. `--dry-run` runs the
   same checks and prints the same selection with each tree's allocated bytes, and it deletes no tree, record or
   last-use file. `--sweep` runs the same checks and removals and then prints the result line (see "The hourly sweep").
4. The pre-sync check and claim: before a sync replaces an owned tree, `remote-exec.pl` checks its activity lock and
   every live process whose cwd, executable, open fd or command line is inside or names the tree. A held lock or a
   matching process keeps the tree and fails the run; sync never stops a process. The claim then writes the tree's
   owner record and creates the tree under the owner lock, and writes the tree's last-use record under its activity
   lock. The claim takes the activity lock without waiting, so a tree that a command holds refuses the claim at once
   with exit 2. A claim whose tree cannot be created removes its record again, so a record and a tree are written
   together and a record outlives an interrupted claim only until the next sweep drops it.
5. The upload: rsync with the filters of "Directory modes", excluding `.git`, `.venv`,
   `__pycache__`, and `rust/target` (a tracked file in the last three is still sent). The filter rules go to a rules file that the upload and the copy-back both read, so a build
   directory with many files does not pass the argument limit; a path with a line break is passed as a `--filter`
   argument instead. After a cargo upload, the local `rust/target` is deleted: the build host owns
   the build outputs. A login link that stops the upload exits 86.
6. The remote preparation, before the command:
   - a synthetic git commit with an `origin/main` ref in the synced tree, refreshed after every
     upload, so tests that read git history pass;
   - a run that names `origin/main` among its arguments (`base-commit.sh`): `origin/main` names the caller's merge base
     with its `origin/main`, the upload is a commit on top of it, and the base tree's objects are sent to the tree once.
     A base-relative check such as `dev/check-key-file-growth.sh origin/main` then diffs against the real base. The
     caller's merge base must exist, or the run stops with exit 2. A run that names no `origin/main` keeps `origin/main`
     at HEAD;
   - when the caller's repository holds the fixture tree `e2fe661ea:scripts` (`base-commit.sh`): that tree's objects,
     sent to the tree once and named by `refs/remote-run/e2fe661ea-scripts`, so the `switch_server` cross-version
     tests export the old scripts;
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
7. The command: cargo, cargo-capable uv commands, and commands that name `--cargo-build` take one of four build
   slots, get sccache and `CARGO_BUILD_JOBS=4` (each run has its own sccache server, see "The sccache servers"), and
   log their slot wait to `slot-waits.log` (`cargo fmt` builds nothing and takes neither); every command runs under
   `nice -n 19`, with `REMOTE_RUN_EXEC=1` in its environment to mark the execution endpoint, inside a
   Landlock signal scope (ABI 6) that lets it signal only processes it started, with writes unrestricted.
   On a kernel below ABI 6, `sudo -n` puts the run in a new PID and mount namespace with its own `/proc` and drops back
   to the caller with no capability; when that fails too, the command runs unprotected and one line names the reason.
   The namespace hides every process outside the run from `/proc`, `ps` and `kill`, keeps the run's mounts private,
   and, like the scope, stops `sudo`. In it the user service manager gives no scope: `systemd-run --user --scope` and
   `systemctl --user` end with `Failed to connect to bus: No data available`, though `systemd-run --user` still starts a
   service. A run that needs a scope goes to another host (see "Build hosts").
   The preparation steps and the command share the run's memory limit of 20 GiB.
   Inside the scope `sudo` stops working, and `kill -0` and reads of `/proc/<pid>/exe`, `cwd` and `environ`
   fail for processes outside it; processes the command starts are unaffected.
8. The copy-back: rsync of the command's changes to the original directory. Its failure is printed, and the run's
   status follows the Exit codes table. A login link that stops it exits 86 and names the command's finished status;
   the command's changes stay on the build host.

`remote-exec.pl` makes itself a child subreaper on the build host, so daemons the command starts,
tmux servers included, are adopted instead of reparented away. It stops every descendant when the
command exits or receives a signal, so a server a verification starts ends with its run, and treats a
closed SSH output channel as a caller disconnect.
Tailscale SSH keeps that channel open after the caller's ssh is gone, so a `run.sh` that receives SIGTERM, SIGINT or
SIGHUP during the command also ends it by the `REMOTE_RUN_ID` in its environment, and exits once the tree's activity
lock is free (at most 15 seconds).
Stopping sends SIGTERM, then SIGKILL two seconds later; any process still alive after eight seconds
is named in the error output. Its pre-sync check and sweep both keep a tree whose activity lock or any process cwd,
executable, open fd or command line uses it. Neither stops a process. Its TMPDIR directories under `/dev/shm`
carry the owning process id and start time, and a later run reclaims the ones no process holds.

## The sccache servers

Each run's sccache server listens on a socket in the run's `TMPDIR` (`SCCACHE_SERVER_UDS`), so no run reaches another
run's server, and the server ends with its run. All servers use one cache directory. In sccache 0.18.0
(`src/lru_disk_cache/mod.rs`) each server keeps its own index of that directory, built at its first lookup: it does not
see an entry another server writes afterwards and compiles that unit again. Writes are atomic renames, and a lookup
that fails, such as for an entry another server evicted, counts as a miss. The size limit applies to each server's
index, so the directory can exceed it by what concurrent servers wrote until a later server's scan evicts down to it.
A server's scan also removes unfinished temp files, which can cost another server one cache write.

## Benches

The perf benches hold the bench lock of the host their caller names, so their runs must not move off it.
`dev/poor-network/run.sh` and `dev/remote-wake/run.sh` need `REMOTE_RUN_BUILD_HOST` and `ENABLE_BUILD_HOST_FAILOVER=0`;
their module checks refuse a run without both. `dev/opening-coldread/run.sh` picks its host with `--pick-host` under failover, then exports
`ENABLE_BUILD_HOST_FAILOVER=0` with that host, because its ssh, scp and rsync staging must reach the host that runs the
command. The improve rounds run their checks on the improve host itself, without the runner, so this
list does not reach them (`dev/improve/landing.md`, Step 4).

A bench run that the runner refuses for disk gets no rerun line. A command with a `cargo` word in it is room-checked, and
when the bench host stays below its free-space floor after cleaning, the stop text says so: the bench host is below its
free-space floor and the bench must run on that host. It names no other host, because the bench lock lives on that host
alone. The runs that hold the bench lock are the poor-network and remote-wake benches, which their module checks mark with
exit 3. `dev/opening-coldread/run.sh` takes no bench lock, so its pinned runs keep the rerun line.

### Timing pairs

A base and a head timing run must measure on one host, so the pair picks one host that passes its floor, and both runs
go there. Pick it with `run.sh --pick-host`, which prints the first listed host that answers and has room after
its cleaning, and pin only the pair's runs:

```sh
host=$(dev/remote-run/run.sh --pick-host)
REMOTE_RUN_BUILD_HOST=$host ENABLE_BUILD_HOST_FAILOVER=0 dev/remote-run/run.sh <base command>
REMOTE_RUN_BUILD_HOST=$host ENABLE_BUILD_HOST_FAILOVER=0 dev/remote-run/run.sh <head command>
```

Do not turn failover off for the whole task: the task's other runs keep moving to a host that has room. If a pinned run
of the pair is refused, its output names the other listed host that passes its floor. Rerun both the base and the head
there with the same pin, so the pair stays on one host (see "Build hosts"). The poor-network and remote-wake benches keep
their own rule even as one side of a pair: they run on their named host only, with its bench lock, and a refusal of
theirs names no other host.

## The hourly sweep

By default a command's call does not sweep. The sweep runs hourly instead, as the CharlieBot scheduled task
`remote-tree-sweep` (cron `17 * * * *`, handler `remote_tree_sweep`). The handler is in
`rust/crates/features/cron/src/remote_tree_sweep.rs`: it runs `dev/remote-run/run.sh --sweep` in the charlie-bot
checkout with the server's `CHARLIEBOT_HOME`. The task's file is in the host's `config.d/cron.d/`, not in this
repository.

- A successful sweep records its summary and its time in the task's `handler_result` line, in the session the task
  is bound to. A failed sweep records the fire as failed and turns that session red. Its record carries the exit code
  and the last stderr lines, so a Tailscale login link (exit 86) or a failed check (exit 87) shows there.
- The sweep has a budget of 570 seconds: the handler's 600-second cap less a 30-second margin, passed to run.sh as
  `REMOTE_RUN_SWEEP_BUDGET_SECS`. The closed task roots are read first, within 240 seconds
  (`REMOTE_RUN_CLOSED_READ_LIMIT_SECS`) and never past the budget. The listing of a host's trees may use 40% of that host's
  part, and the batch of the trees 70% of it. A host's part is the time left divided by the hosts still
  to do, this host included, so a slow host leaves each later host its part. Its room then gets what is left, divided the
  same way. Each remote call handles its first tree, so a
  sweep makes progress whenever the tree owner lock is free. A wait for that lock ends at the budget of the call that
  waits (see the lock paragraph in "Configuration"), so a lock that another process holds for a long removal ends the
  sweep at its share, not at the cap. A sweep that still runs past the 600-second cap is stopped: the handler kills
  run.sh's process group, which holds run.sh and the ssh processes it started, and records the fire as failed with
  `exceeded 600 seconds, stopped run.sh`, followed by the last stderr lines that run.sh wrote before the stop. The
  connectivity check runs under `timeout` in a group of its own; that group ends at its own 60-second limit, at most
  65 seconds later.
- A sweep makes a fixed number of remote calls on each host: the state read, the listing of the gone and closed trees,
  the batch that decides the other trees, and the cleaning request. The number does not grow with the trees. The tree
  work runs in one child process per tree on the build host, and a tree's removal finishes before the call stops.
- The sweep covers every listed host. A host that does not answer is named and skipped, the other hosts are still swept,
  and the sweep then exits 86 or 87, so the fire is recorded as failed.
- With the floor on, every sweep runs a cleaning request on each listed host after that host's tree part, also when the
  tree part is cut short or fails for one tree. It removes the finished trees' build directories, then the least recently
  used ones until the host has its level, under the same checks as a run (see "Cleaning"). A host still short after
  cleaning is not a sweep failure: the next command goes to another listed host with room, or stops with exit 87 when none
  has it.
- The result line is `sweep: removed N trees, kept M trees, not reached K trees, room: <room>, cut short: <yes|no>`,
  with `, closed task roots read cut short` appended when the closed roots read reached its limit, and
  `, the tree owner lock stayed held on <host>` appended when a sweep call stopped at that host's tree owner lock.
  `removed` and `kept` count the trees the sweep decided, and `not reached` the trees the budget ended before. `room` is
  `removed J build directories, free X GiB on <host>, floor reached` or `... floor not reached` for each host, joined by
  `; `, or `none` when no cleaning request ran. `cut short` is `yes` when a tree was not reached, a room stopped at its share, or the closed
  roots read was cut short; that read leaves every tree open, so no tree is removed as closed in that run.
  The per-tree log lines name each removed and kept tree and its reason.
- A tree the sweep does not reach is decided by the next sweep first. The sweep reads the owner records oldest first,
  and each tree it reaches gets its owner record a new modification time, so a cut sweep leaves the trees it did not
  reach at the front of the next one. A tree that is due for removal waits for the next hourly sweep. The sweep runs
  only while the server and its scheduler run: a stopped server records no sweep and turns no session red.

## Exit codes

| Code | Meaning |
|---|---|
| command's own code | A listed build host answered; the exit code comes back unchanged, 255 included. A failed copy-back of the command's changes does not replace a non-zero code: the copy-back failure is printed and the command's code comes back. A login link that stops the copy-back is the exception: it exits 86 whatever the command's code (see 86). A command that succeeded takes the copy-back's status. |
| rsync's own status | An upload (step 5) or a copy-back (step 8) fails with no Tailscale login link. The failure is printed with rsync's output. An upload exits with rsync's status. A copy-back exits with it when the command succeeded; otherwise the command's code comes back. |
| 2 | The runner refused the run because an argument, configuration, ownership, process inspection, module, pre-sync or removal check failed. It also replaces the command's code, whatever that code was, when a process the command left behind outlives the stop wait. |
| 86 | No listed build host answered or had room, and at least one showed a Tailscale login link. ssh-guard stopped that check at the link, so the run did not wait. The runner prints a stop text that tells the agent to end the run and report the blocker, with the full `/host-auth` page URL, and names each host and its failure. A login link that stops a step after the host was chosen (the sync, the command, or the copy-back), or the program sync that the host choice makes, also exits 86, with the same stop text and `/host-auth` page. |
| 87 | No listed build host answered or had room, and none showed a login link: each failed its check, ran past its 60-second limit, or had no room after cleaning. It names each host and its failure, and prints no `/host-auth` URL. With failover on, for a bench run, or when no other listed host passes its floor, the runner tells the agent to end the run and report the blocker without retrying. A pinned run that names another listed host with the floor instead prints the pin to rerun there, and exits 87 without the stop text (see "Build hosts"). |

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
