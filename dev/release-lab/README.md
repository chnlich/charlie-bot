# Release lab

The release lab is a timing harness for CharlieBot's release flow. It serves a generated stand-in production server,
runs `scripts/release.sh`, `scripts/switch-server.sh` and the surrounding stages against it with the real scripts, and
prints one JSON line per attempt. The line times each stage from the release's start to `server_ready`, including the
two checks that need a model. The lab never writes a live CharlieBot home, release root or tmux server.

The lab's caller entry is `dev/release-lab/remote.sh`. It runs the measurement through `dev/remote-run/` on one pinned
build host: the stand-in server's start, stop and restart, the flow scripts, the tmux server and the model calls all
execute there. The caller host starts no server process. Its only lab work is the read-only probe-endpoint read, the
one-time key copy and the remote-run call itself. `dev/release-lab/run.sh` is the execution side; it refuses a
measurement unless the caller entry sets `ENABLE_RELEASE_LAB_SERVER_LIFECYCLE=1` in its remote command.

## Host pin and comparability

The measurement's value is longitudinal comparison on one machine. `remote-run` can otherwise select a different build
host between calls, so the documented release-lab usage pins it. Name the bench host yourself; do not take it from
`--pick-host`, which prints the first listed host that qualifies:

```bash
export REMOTE_RUN_BUILD_HOST='<listed alias>' ENABLE_BUILD_HOST_FAILOVER=0
```

Export the pin before building or measuring, and keep the same value for the whole comparison series; do not re-pick a
host per run. `build.sh` and `remote.sh` refuse the run without it. `build.sh` needs the same pin because the installed
release tree lives on the build host beside the lab state.

Every flow and start JSON line carries `execution_host`, read from the execution host when the line runs. Compare rows
only when their `execution_host` values match; if the pin ever changes, start a new baseline. Rows written before this
migration measured the caller host, carry no `execution_host` field and are not comparable with post-migration rows.
The timing semantics changed: post-migration values are build-host measurements.

## Probe endpoint and model key

The stand-in's model comes from the first endpoint member of `backends.calls.probe`. `remote.sh` reads that member on
the caller through the same endpoint-member resolution the release trial uses. This is a read-only configuration read.
It passes the member's whole option record to the execution side: its id, type, model, endpoint URL, credential name,
declared context window, request headers, effort and fixed request-body fields travel unchanged. It passes no key. The
id travels because the backend type's usage-source attribution rule constrains option ids.

`RELEASE_LAB_KEY_FILE` is the mode-600 key file for that credential on the caller host. `--prepare` copies its bytes to
the pinned build host over ssh stdin as `$RELEASE_LAB_DIR/probe.key`; the key never travels as a command argument and
the caller's source file stays untouched. The lab uses that copy for the stand-in home and the startup-lab live home.
`--teardown` deletes every execution-host copy of the key: the copy itself, the stand-in home and the startup-lab live
home's credentials.

The measurement makes real model calls. The pinned build host must reach the probe member's endpoint; a host that
cannot reach it is not a usable release-lab host.

## The experiment

The lab's parts:

- a generated seed home (seed 1, one live process per live run), with the probe endpoint's backend values substituted;
- one synthetic prior-switch record with no live runs, regenerated for each attempt because the switch preflight
  requires a completed prior switch;
- a bare git origin and a flow checkout at `--flow-ref`, which the flow's scripts run from;
- a mock `gh`, which answers the release preflight's CI reads and serves release asset downloads from the lab's
  installed copies;
- a stand-in production server: a copy of the seed home, served by the `--from` release from a tmux pane on the lab's
  own socket and port. The tmux server exists only inside the one remote execution; nothing survives remote-exec's
  descendant cleanup by design;
- a `systemd` user scope around the lab with `MemoryMax` (default `24G`);
- the flow's real unit install, which writes the execution host's user unit directory and reloads its user manager;
  the lab also enables and starts `charliebot-agents.slice`, reproducing the host state `scripts/setup.sh` creates.
  It does not enable `charliebot-boot.service`. These are the only persistent writes outside `$RELEASE_LAB_DIR`;
  `--mode starts` also holds its short `/tmp` tree-root symlink during a run, and cleanup removes it;
- background readers, which read a large file in small chunks during the flow's gate so page-cache pressure is part of
  the measurement.

Host-specific values stay in the caller's environment:

| variable                  | meaning                                                                   | default      |
| ------------------------- | ------------------------------------------------------------------------- | ------------ |
| `REMOTE_RUN_BUILD_HOST`   | the one build-host alias the lab uses                                     | required     |
| `ENABLE_BUILD_HOST_FAILOVER` | `0`; keeps every lab call on the pinned host                           | required `0` |
| `RELEASE_LAB_DIR`         | the lab's state directory on the execution host                           | required     |
| `RELEASE_LAB_REPO_URL`    | the charlie-bot clone URL reachable from the execution host               | required for `--prepare` |
| `RELEASE_LAB_KEY_FILE`    | the caller's mode-600 key file for the probe credential                   | required for `--prepare` |
| `RELEASE_LAB_PORT`        | the stand-in server's port                                                | `18900`      |
| `RELEASE_LAB_TMUX_SOCKET` | the lab's tmux socket name                                                | `release-lab` |
| `RELEASE_LAB_SCOPE_MEMORY` | the lab scope's `MemoryMax`                                              | `24G`        |
| `RELEASE_LAB_READER_SECONDS` | the reader lifetime cap from the gate's start                          | `1800`       |
| `RELEASE_LAB_READER_SLEEP_MS` | the pause between one reader's 1 MiB reads                             | `12`         |
| `RELEASE_LAB_KEEP`        | `1` keeps a run's stand-in home and logs                                  | `0`          |

A value the caller exports reaches the execution side through the remote command. Values that the caller does not set
keep the defaults above.

## Build

Install one commit's release on the pinned build host:

```bash
dev/release-lab/build.sh <worktree at the commit> "$RELEASE_LAB_DIR/bin/<commit>"
```

The worktree's HEAD names the commit; the build goes through `dev/remote-run/cargo-slot.sh` on the pinned host. The
install writes the release binaries, the lab tools and a `COMMIT` file under the lab bin directory. Build the `--from`
and `--to` commits. `--flow-ref` names the commit whose scripts run; it needs no build of its own.

## Run

Prepare once:

```bash
dev/release-lab/remote.sh --prepare --to <commit>
```

Then measure:

```bash
dev/release-lab/remote.sh --from <commit> --to <commit> --flow-ref <commit> --runs 3 --readers 2
```

Each attempt resets the stand-in home from the seed and runs the flow for real.

### What gets timed

The JSON line carries one field per stage. Fields for a stage the flow does not run are null; every row keeps the same
keys.

| field              | meaning                                                                                 |
| ------------------ | --------------------------------------------------------------------------------------- |
| `run`              | the attempt index                                                                       |
| `from`             | the old commit                                                                          |
| `to`               | the new commit                                                                          |
| `flow_ref`         | the commit whose flow scripts run                                                       |
| `model_stages`     | `true` when this flow shape runs the trial stage, `false` when it does not              |
| `download_s`       | the release preflight and asset download, answered by the lab                            |
| `units_s`          | the release's user-unit install and manager reload                                      |
| `trial_s`          | the serve trial, when the flow shape runs one                                           |
| `rehearsal_s`      | the whole delegation rehearsal, when the flow shape runs one (released through agents)  |
| `install_s`        | the release directory install                                                           |
| `preflight_s`      | the switch's checks before the port-freezing gate                                       |
| `gate_s`           | the port-freezing gate itself                                                           |
| `stop_s`           | the old server's stop                                                                   |
| `start_s`          | the new server's start to `server_ready`                                                |
| `probe_s`          | the switch's model probe                                                                |
| `delegation_s`     | the switch's delegation readiness check                                                 |
| `downtime_s`       | the port's unserved span, from old-server stop to the last start reaching ready         |
| `ready_in_ms`      | from process start to `server_ready`                                                    |
| `read_bytes`       | storage bytes the new server read before `server_ready`                                  |
| `release_to_live_s` | from the release's start to the new server's first `server_ready`                     |
| `live_runs`        | live runs the switch recorded before the swap                                           |
| `reattached`       | the switch's readback verdict for the recorded live runs                                |
| `verdict`          | `live`, `switched_back`, `kept_reported`, `switch_failed`, `start_failed` or `flow_stopped` |
| `switch_exit`      | the switch's exit code                                                                  |
| `load1`            | the execution host's one-minute load at the attempt's start                             |
| `proc_entries`     | the execution host's `/proc` process entries at the attempt's start                     |
| `execution_host`   | the identity the execution host reports at run time                                     |
| `readers`          | background readers during the gate                                                      |
| `gate_wait_samples` | samples the gate waited for the root disk to quiet                                       |
| `download_source`  | `lab` (the mock-gh path)                                                                |

`release_to_live_s` is the line's summary number. `verdict` is useful mainly in failure rows, where later stage fields
are null.

### Model checks across flow shapes

The lab follows either shape of the flow. A `--flow-ref` whose `release.sh` runs a trial gets the trial stage script
from it, with the lab's override applied, and `CHARLIEBOT_TRIAL_LIVE_URL` pointing the trial's live-server probe at the
stand-in. A `--flow-ref` whose `release.sh` runs no trial gets no stage script. `model_stages` is `true` in the first
shape and `false` in the second. In both shapes `probe_s` and `delegation_s` time the switch's two post-ready model
checks.

## Memory cap and resource pressure

The lab runs inside a `systemd` user scope created with `systemd-run --user --scope -p MemoryMax=...` (default `24G`).
The scope confines the flow scripts, the readers and the mock-home live processes. The stand-in server itself moves
into `charliebot.slice` through the real launcher, as a production server does, so the lab's cleanup stops it explicitly
rather than relying on the outer scope. `--teardown` skips the scope so it can clean up even when `systemd-run` is
unavailable.

The serve trial itself further constrains its server scope with trial-specific cgroup properties. Those come from
`scripts/release/trial.sh` and `scripts/release/trial-oomd.sh`, not from this harness.

## Server-start timing (`--mode starts`)

The flow mode measures the release path. The starts mode isolates server startup on the execution host: it reuses the
generated seed home, evicts the copied home's cached pages, starts the `--to` release's server under K background
readers, and times the span to `server_ready`. It never serves the stand-in port or runs the flow.

```bash
dev/release-lab/remote.sh --mode starts --to <commit> --runs 3 --readers 0,1,4,8
```

For each `readers` count in the comma-separated list it runs `--runs` starts and prints one JSON line per start:

```json
{"kind":"start","to":"<commit>","cache":"cold","readers":8,"run":1,"ready_in_ms":823,"read_bytes":734003200,"load1":0.42,"proc_entries":1214,"execution_host":"<identity>","exit":0,"void":false}
```

`--flow-ref` defaults to `--to` here and selects the startup-lab scripts. The server binary comes from the `--to` build;
the harness launcher and mock-home binaries are the fixed tools installed by `--prepare`. No stand-in server is up in
this mode, so the probe endpoint answer travels through the trial's answer-file variable. The lab stages a copy of
`startup-lab.sh` whose only change points the trial tree at a short `/tmp` symlink, keeping browser and tmux socket
paths inside their kernel limit while the tree itself stays in `$RELEASE_LAB_DIR`; cleanup removes that symlink.

## Standby cancellation (the invariant the gate exists for)

The switch's gate exists because a new server is born without its predecessor's in-flight runs. This harness exercises
that with seed 1's live processes: the gate samples the port, waits for quiet, and the swap happens with the port
frozen. When the pre-switch server had a live run, the new server reattaches the delegation check; the JSON line's
`reattached` records whether it did. The seed-generated sessions are what make that measurable, and `live_runs` counts
how many the switch recorded.

## Debugging

A flow attempt writes `release.out` and `switch.out` under `$RELEASE_LAB_DIR/runs/<ts>-run<N>/`; the release's stage
logs are under `$RELEASE_LAB_DIR/logs/release/` and the stand-in server's logs under `$RELEASE_LAB_DIR/logs/server/`.
`RELEASE_LAB_KEEP=1` also keeps the stand-in home at `$RELEASE_LAB_DIR/standin`; otherwise each terminal flow outcome
removes it. `--teardown` removes the key file, the stand-in home and the startup-lab live home's credentials. It leaves
the generated seed, the git origin and flow checkout, the tools, `bin/`, `runs/` and the logs in place. The execution
host's user unit files and the enabled agents-slice state stay as the flow last installed them.

When a run fails, read its `release.out` or `switch.out` first. `switch.out` names the switch's own detailed log, and
`logs/server/` holds the stand-in server's log. The lab's state and these logs are on the host named by the row's
`execution_host`, not on the caller host.
