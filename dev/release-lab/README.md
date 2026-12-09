# Release lab

The release lab runs CharlieBot's release flow against a stand-in production server and prints one JSON line per run.
It measures the flow from the start of `scripts/release.sh` to the `server_ready` of the server the switch starts, and
times the two checks that need a model after it, so a change to the flow, the start, the disk gate or the post-ready
checks can be compared on one machine before it reaches a live host.

## The stand-in production server

The stand-in home is the task-tree mock home that `scripts/release/startup-lab.sh generate` writes (seed 1, a live
process for each live run), so no real session directory is copied. The `--from` release serves it from a tmux pane on
the lab's own socket and port, and the flow's scripts address it through environment overrides: `CHARLIEBOT_HOME`,
`CHARLIEBOT_RELEASES_DIR`, `CHARLIEBOT_RELEASE_LOG_DIR`, `CHARLIEBOT_LOG_DIR` and `CHARLIEBOT_TMUX_SOCKET`. A flow ref
that still runs the trial probes the live server at `127.0.0.1:18498` unless `CHARLIEBOT_TRIAL_LIVE_URL` names another
server; the lab sets it to the stand-in.

Everything the lab writes lives under `RELEASE_LAB_DIR`. The lab never reads or writes a live CharlieBot home, release
root or tmux server, and it opens no port another host's server uses.

## Host values

No value in this directory names a host, a user or one machine's path. The lab takes them as environment. The stand-in's
model, endpoint and credential name are not environment: they are the member the host's live server selects for
`backends.calls.probe`, read with `charliebot backend resolve --call probe` at the start of each run.

| Variable | Meaning |
|---|---|
| `RELEASE_LAB_DIR` | the lab's state directory, absolute |
| `RELEASE_LAB_REPO_URL` | the charlie-bot clone URL `--prepare` clones the lab's git origin from |
| `RELEASE_LAB_KEY_FILE` | a mode-600 file holding the key of the probe member's credential; `--teardown` deletes it |
| `RELEASE_LAB_PORT` | the stand-in server's port (default 18900) |
| `RELEASE_LAB_TMUX_SOCKET` | the lab's tmux socket name (default `release-lab`) |
| `RELEASE_LAB_SCOPE_MEMORY` | the lab's systemd user scope memory cap (default 24G) |
| `RELEASE_LAB_READER_SECONDS` | the cap on how long the flow's readers run from the gate's start (default 1800); they stop at the gate's first waiting sample |
| `RELEASE_LAB_READER_SLEEP_MS` | the pause between one reader's 1 MiB reads (default 12) |
| `RELEASE_LAB_KEEP` | keep a run's stand-in home and logs for inspection (default 0) |

The lab runs inside a systemd user scope with `RELEASE_LAB_SCOPE_MEMORY`, and it stops every process it started when it
ends, so a lab host's process count returns to where it was.

## Builds

The lab reads release binaries built on the lab host for that host's architecture; it never downloads a CI artifact.
`build.sh` builds the commit of the worktree it is given through `dev/remote-run/` and installs the files:

```sh
dev/release-lab/build.sh <worktree at the commit> <lab bin dir on the build host>
```

It writes `<lab bin dir>/release/` (the CI artifact's `charliebot-server`, `charliebot`, `release.log` and
`sha256sums.txt`), `<lab bin dir>/tools/` (`mock-home` and `startup-lab-launcher`) and `<lab bin dir>/COMMIT`. The lab's
download stage serves `release/` as the CI artifact and the JSON line marks that stage `"download_source":"lab"`.

## Run

```sh
dev/release-lab/run.sh --prepare --to <commit>
dev/release-lab/run.sh --from <commit> --to <commit> --flow-ref <commit> --runs 5 --readers 2
dev/release-lab/run.sh --mode starts --to <commit> --runs 3 --readers 0,1,4,8
dev/release-lab/run.sh --teardown
```

`--from` is the release the stand-in serves, `--to` the release the flow ships and `--flow-ref` the commit whose
`release.sh` and stage scripts run. The lab runs either shape of the flow, and the line's `model_stages` says which one
ran. A `--flow-ref` whose `release.sh` runs the trial runs that ref's own copy of it, staged beside the flow's scripts as
`trial-lab.sh` with the override patch in `dev/release-lab/overrides/` applied when the ref predates the lab's marker and
the stage still has the behavior the patch overrides. A needed patch must apply, or the run stops, so a copy differs from
its flow-ref by the override alone. A trial without a live-version probe needs no live-server URL override. The lab stages
no rehearsal copy, so a `--flow-ref` whose `release.sh` runs a rehearsal runs that ref's own rehearsal script, which
takes the lab's port range when it reads `CHARLIEBOT_REHEARSAL_PORT_MIN` and `_MAX`. A `--flow-ref` whose `release.sh`
runs no trial gets no copy, and the run removes a stale one an earlier leg left behind: untracked files survive the
checkout's `git reset --hard`.

The switch is timed from mark lines that `switch-server.sh` logs only when `CHARLIEBOT_SWITCH_LAB_MARKS` is 1. A
`--flow-ref` whose own file carries them runs that file; an older one runs the lab's copy in `scripts/lab-switch/`, with
the flow's slice-unit install beside it because the switch re-executes itself by that name. The run refuses the copy
unless it is that release's file plus the mark lines and nothing else.

Each flow attempt prints one JSON line with the stages' seconds (`download_s`, `units_s`, `trial_s`, `rehearsal_s`,
`install_s`, `preflight_s`, `gate_s`, `stop_s`, `start_s`, and after `server_ready` `probe_s` and `delegation_s`), the
`downtime_s` the port spent unserved, `ready_in_ms`, `read_bytes`, `release_to_live_s` (to the ready, so the model
checks are no part of it), `live_runs`, `reattached`, `switch_exit`, `verdict` (`live`, `switched_back`,
`kept_reported`, `flow_stopped`, `start_failed` or `switch_failed`), the host's one-minute load at the start and the
host's `/proc` entry count at the start (`proc_entries`, which the gate's read-table walks cost scales with).

The stand-in's model is the probe member's, so `probe_s` and `delegation_s` from a run before the lab resolved that
member are not comparable with later ones. The first run after it sets the new baseline.
`kept_reported` is the switch's exits 3 to 6, where the new release keeps serving: a switch back that failed, a
recorded run that died, an old release that refused the home, and a model-side check that failed twice. `reattached` is
the switch's readback verdict, so a `switched_back` run records it as the switch back read them. `flow_stopped` and
`start_failed` attempts are retried until `--runs` runs reached the switch, up to `--runs + 2` attempts.

`--mode starts` prints one line per cold start of `--to` on the seed home: `ready_in_ms`, `read_bytes` and the reader
count. Its readers start when the trial creates the server log and stop at `server_ready`.

## Disk readers

The switch's disk gate samples the root disk's read rate over ten seconds and waits while the rate stays above 40 MB/s.
`readers.sh` starts the configured number of readers at a fixed point of each run (the gate's start for a flow run, the
server start for a start-matrix cell), each streaming the seed home's largest file through `O_DIRECT` in 1 MiB blocks,
so no reader file of its own is written. A flow run's readers stop at the gate's first waiting sample: the gate reads
its two process tables before it samples the disk, so the readers must cover that stretch for the sample to be theirs.
The JSON line's `gate_wait_samples` records how many samples the gate waited.
