# new-since-visit-replay

Replays recorded session opens through the "N new since your last visit" marker
(`web/static/js/chat/new-since.js`) to measure what the marker would have shown on
real usage.

## What it does

Two stages, both faithful to the shipped code:

1. `new-since-replay` (Rust bin, `rust/crates/app/server/src/bin/new-since-replay.rs`)
   rebuilds each open's bootstrap payload. For every recorded open it truncates the
   session's archive files and live `chat_events.jsonl` at the open's timestamp
   inside a scratch home (symlinks for everything else), rewrites
   `metadata.json`'s `archive_offset`, and calls the store's own
   `build_bootstrap_payload` — so the message window, `older_for_you` rows and
   `has_more` are what the server computed at that moment. A worker-profile
   session's transcript folds `data/runs/` instead: each run joins the scratch
   home once the open passes its creation, its `events.jsonl` (plain or `.zst`)
   cuts at the open's timestamp, and its `metadata.json` reads the state the open
   would have seen — a run that had not ended reads `pid: null`, the live queued
   shape. Run liveness cannot be replayed, so a run live at the open reads
   `queued`, not `running`.
2. `replay.mjs` loads the page's real modules (`namespace.js`, `shared.js`,
   `for-you.js`, `new-since.js`) into a vm context and runs `Chat.NewSince.spec`
   over both views' item lists exactly as the turn engine does. `last_seen_seq`
   follows the read path: every recorded open is an in-page `userStarted` switch,
   whose catch-up end posts the read unconditionally, so the next open reads this
   open's newest window index.

## Inputs

- `--home <CHARLIEBOT_HOME>`: the home holding `sessions/<id>/` (the recorded opens'
  event logs).
- `--opens <opens_join.json>`: `{session_id: {opens: ["YYYY-MM-DD HH:MM:SS.mmm", ...]}}`,
  join of the page's switch telemetry (`extract.json` `switches`, in-page
  `userStarted` opens only) with the session directories.

## Run

```
dev/new-since-visit-replay/run.sh --home ~/.charliebot --opens opens_join.json --out /tmp/replay
```

`run.sh` runs the bin then `replay.mjs`. The bin must be an x86_64 build —
this host cannot compile and one build host is aarch64 — so build it on an
x86_64 build host and name the copy:

```
dev/remote-run/cargo-slot.sh build -p charliebot-server --bin new-since-replay   # on an x86_64 host
NEW_SINCE_REPLAY_BIN=<path to the copied binary> dev/new-since-visit-replay/run.sh \
  --home ~/.charliebot --opens opens_join.json --out /tmp/replay
```

Outputs in `<out>/`: `opens.jsonl` (per-open windows), `replay_results.jsonl`
(per-open, per-view spec answers) and `replay_report.md` (coverage, divider-count
distribution, examples). `dev/new-since-visit-replay/reports/` holds the report of
record.

`dom-check.mjs` is the live counterpart: against a running server on a synthetic
home it opens one session in headless Chrome and reports the marker rows the
engine drew (`[data-new-since]` divider/mark, label text, divider position), with
an optional PNG capture that waits for the marker.

## Approximations

- An open sees events timestamped at or before it; boundary clock skew can move an
  event across the cut.
- The read posts at catch-up end, so events landing during the switch count as
  seen though the window lacks them.
- A session's first recorded open has no known prior position and reports apart.
- A worker run live at the open reads `queued`, not `running` — run liveness
  cannot be replayed.
