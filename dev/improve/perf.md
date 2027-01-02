# Improve direction: performance

You run the performance direction of the improve loop.
In an improve round, follow `$IMPROVE_KIT_DIR/dev/improve/landing.md` for the round protocol.
That file carries the shared round contract.
Your branch prefix is `improve/perf/`.

## Scope

Keep performance changes in:

- the server code in `rust/`
- the pages in `web/`

landing.md's moved-code rule covers the references outside this scope.
A change to a web page takes its screenshots and serve trial from landing.md's Web page evidence section.

## Topics

Rank topics by the user's wait in seconds: page topics use the page-load interval, and GET-route topics use
the time that the live server's request log shows for requests of the user's pages. The session that starts
the round reads that log and gives the reading in the round's note, because the round's own host has no live
server. A route without a live reading ranks by slow-network transfer time. A round whose route topic comes
from a live reading states that reading beside its mock-home timing in the report. When the mock home does
not show the wait, the report says so, and the round does not count a faster mock-home time as the repair.
Byte-class and ratio-class scenarios in the poor-network bench do not rank. The bench's verdict decides
whether a round whose change can affect one of those scenarios takes it as a topic.
The poor-network rule sits in its own section, `## Poor-network scenarios`.
Before you choose a topic, read section Outcome of skill `improve-worker`. It sets the limit calculation and the order of repairs.

A topic whose target is the first screen (first paint or first message) needs a first-paint metric, which the bench
does not have. Skip such a topic in a round until a kit change adds that metric.

## Closed topics

- Topic: the chat page's sidebar rows deferred to the listing route.
- Round: 20261212T1440Z. Report: `evidence/20261212T1440Z/report.md`, in the bench host evidence root.
- Reason: the change adds a listing request that the page-load interval counts. The interval ends at the last
  counted byte, so this design cannot shorten it.
- Measured rows: fixed pair, median of 10, origin/main `9d51ad349` against the fixed commit `bcece5def`.
  - chat cold: 17193.5 ms to 17243.5 ms (+50.0 ms).
  - chat repeat: 4267.0 ms to 4698.5 ms (+431.5 ms).
  - chat warm bytes: 12969 to 15554 (+2585 B).
- Recovery: the topic branch `improve/perf/chat-sidebar-first-screen` is deleted. Commit `bcece5def` is in
  `evidence/20261212T1440Z/chat-sidebar-first-screen-bcece5def.bundle`, a git bundle with prerequisite `9d51ad349`.
- Date: 2026-12-12.

- Topic: `Store::control_lock` holds queue every internal write. The lock stays one lock. Under it no code waits for
  an fsync or replaces a file with a plain rename. `charliebot_core::control_hold` enforces both for the writers of
  `fsutil` and for the append sync tickets: it fails a debug build and logs `disk_wait_under_control_lock`. It sees
  neither a direct `std::fs` call nor a `spawn_blocking` closure. No code is meant to read a whole cold history under
  the lock; nothing checks that, and a history change after the warm-up read can still force one. Reopen the topic when
  a `slow_control_lock` line shows a wait or a hold of over 1 s. Splitting the lock still needs the approver's approval.

## Poor-network scenarios

An improve round measures the serve trial.
A round does not run the poor-network bench.
A round runs `$IMPROVE_KIT_DIR/dev/improve/page-load/perf-side.sh` for each side.
The bench's shared scenario definitions and target verdicts live in `dev/poor-network/profile.mjs`.
The bench's verdict is authoritative; do not copy target values into this direction.
A scenario that passes before and fails after blocks landing.
When a change needs poor-network rows, the round opens or keeps its pull request.
The round records `poor-network rows pending` in the pull request body.
The round does not merge that pull request.
The poor-network rows for such a change run outside the round, through the route that the parent session names.

A serve-trial side takes the bench lock once and waits at most `IMPROVE_TRIAL_LOCK_WAIT_SECONDS` (default 900, the
round's 15 minutes) for it; the bench's `--lock-wait` bounds a different wait and is not the round's limit. If the
wait expires, the timed-out side takes no measurement. The round reports no result from an incomplete pair, stops
without opening a pull request and names the held bench lock in its stop reason. The next scheduled fire tries again.

## Binaries

The before and after servers' binaries follow landing.md's Web page evidence section.

A test that the pull request adds or changes stays within 0.1 s both in the parallel run and when run alone. The
pull request's CI run enforces this: the gate (`dev/check-unit-test-time.mjs --touched-base <base sha>`) judges each
such test, in the Rust and the node suites, at 0.1 s alone, and the pull request evidence reports each such test's
alone time. For every other test in the suite, the repository gate (`dev/check-unit-test-time.mjs`, 0.15 s alone by
default) is the only time limit: a test whose shortest alone run exceeds 0.15 s fails it, and one between 0.1 s and
0.15 s is listed as a reminder. The round runs the gate with `CARGO_TARGET_DIR` set to the direction's pinned target
directory, `~/.cache/improve-target/<direction>`, so its builds stay out of the clone's `rust/target`.

## Serving

Each side runs one serve trial against the shared mock home, as landing.md's Web page evidence section sets, and a
perf side holds the bench lock through its measurements because it reports timing; builds stay outside the lock, and
the round's scope owns the memory limit — the trial adds no separate scope. The mock-home check is a prerequisite for
each side; if its server reads outside the shared mock home, stop the round without using that side's evidence.

The parts of a measurement run one after the other: the builds, then the before side, then the after side.

The before and after workload uses the same host, fixture, measurement order and load model. A result is reported
only when both sides complete under comparable conditions.

## Measures

Report latency as the median of 50 requests, after 5 warm-up requests. Keep warm-up requests out of warm samples and
keep cold samples representative of first requests. Apply the same sample treatment to both sides.

Search latency covers a common query, a query that matches 200 rows and a rare query against the mock home's fixed
word list. Measure each query with the latency rule above. Keep its background event load separate from the shared
task-tree load, and preserve both workloads between sides.

Cold-query latency represents the first query with server content uncached, without changing the shared mock home.
Take 10 cold samples per round and report their median.

Startup latency is the interval from the server's first log timestamp to its first successful HTTP request. Repeat
five runs and summarize them with their median.

Memory reports sampled peak RSS as the largest resident-page count read from `/proc/$CHARLIEBOT_SERVE_PID/statm` at
1 ms intervals during the fixed 200-request workload, converted to KB with the host page size, with pre-workload and
post-workload `VmRSS` snapshots from `/proc/$CHARLIEBOT_SERVE_PID/status` and `VmHWM` as lifetime context. Use
read-only procfs access and the same method on both sides, and name the method, interval and sample counts in the
pull request evidence; the sampled peak can miss spikes shorter than 1 ms. CPU reports user and system CPU time
spent serving those 200 requests, with the workload identical between sides.

Slow-network page loads run in Chromium over the poor-network bench's shared link profile: the shaping proxy
(`dev/poor-network/proxy.mjs`) in front of the TLS front (`dev/poor-network/front.mjs`). The page-load driver is
`dev/improve/page-load/`. If Chrome, the shaping proxy, the TLS front or a network log is missing on the host, the
driver stops and names the missing part, and the round reports that defect instead of substituting another link
model or browser. A load includes the document, its GET API responses and its referenced static files in served
order, under one counting rule: each startup GET counts once; repeats of recurring polls (status, badge) do not
count; the first status request counts; and each URL counts once. Count all response-body bytes received by the
client for the counted requests. The measured pages are the chat page with the largest mock-home session open, that
session's events viewer and the home page. Each page takes 10 cold loads, 5 warm-up loads, 10 warm loads and 10
repeat-visit loads, and reports the median of each kind:

- Cold: each cold sample starts in a new browser context, with no cache and no open connection.
- Warm: each warm sample is one session of 15 loads in one browser context. Loads 0 to 4 are the warm-up loads, and
  loads 5 to 14 are the measured warm loads; the warm median is the median of the measured loads.
- Repeat visit: each sample loads the page once in a fresh context without measuring it, so the browser stores the
  responses. Then the sample waits until the page shell of the running release is stored — the same condition as
  the poor-network warm; a page that carries no shell has no wait — and only after that measures a repeat visit that
  reuses those stored responses. The wait runs outside the measured load and is recorded as `shell_wait_ms` (null
  for a page with no shell); a shell not stored within 300 seconds refuses the repetition. This start condition is a
  definition change: no repeat row measured before it is compared with one measured after it.

On chat warm and repeat visits, the first sidebar status poll can end the interval about three seconds after
initialization. Until you measure the newest message paint, an unchanged interval cannot establish that a change
had no effect on how soon the reader saw the message.

For chat cold, warm and repeat, read the samples and median in milliseconds from `newest-message-<label>.json`.
They run from the M3 navigation start to Chrome's first visible content paint of the newest message in the chat view.
An empty view reports 无. A paint timeout fails the measurement. Set `ENABLE_NEWEST_MESSAGE=0` for the control run.

Clock refusals: the clock check of each sample runs right after that sample's session, outside every measured time.
A sample that the clock gate (M3) refuses is discarded and measured again from its start state, so each row keeps
its full sample count. The discarded unit is the smallest one whose repetition keeps the row's meaning: the cold
session for cold, both loads of the repetition for repeat visit, and the whole 15-load warm session for warm, whose
measured loads are read by their position in that session's NetLog. Each row and each preload-pair repeat leg
discards at most 10 repetitions — for warm, a repetition is the whole 15-load session — and a refusal past the
bound stops the side with the clock gate's message; a count refusal, a match refusal and every other error stop the
side without a re-measure. The side output reports each row's discards: `cold_discarded`, `warm_discarded` and
`repeat_discarded` on the PAGELOAD line and `discarded` on each PRELOAD_LEG line, each 0 when nothing was discarded,
and `<name>_offsets_ms` gives each discarded repetition's refused offsets when a count is not zero; the JSON series
carry each row's discards as `discarded`. A discarded attempt keeps its NetLog file, named with its attempt number
(`-retry<n>`), and its gate dump.

M1 (idle voice prefetch): The idle voice prefetch is the page's requests for its voice module's static files after
the load event. It does not count toward the page-load interval that M3 defines; each round row reports its bytes
and time separately, as background cost. Any request that the user does not wait for stays out of the page-load
interval.

M2 (cacheability candidates): A candidate that changes cacheability is measured with the same page-load interval on
both visits: its cold load in a new context, and its repeat-visit load, which reuses the responses that the browser
stored on the earlier visit. The candidate passes only when both its cold load and its repeat-visit load are no
worse than the baseline. A gain on one visit never offsets a regression on the other.

M3 (page-load interval): A load's page-load interval is the wall-clock length from the start of its navigation to
the final response byte of the counted requests: time that two or more requests share counts once, so concurrent
requests never add up, and idle gaps count. The interval starts when the browser sends the first request for the
navigation — the navigation request itself or a navigation preload sent with it; a service worker's later fetches do
not set the start. Each side computes the interval of each load from its own
browser netlog by the same method, and `dev/improve/page-load/` is the authority on the pairing, clock-offset and cached-answer
rules it applies. A navigation has exactly one document: the response that answers its main-frame navigation,
whether a network 200 HTML, a 200 HTML a service worker hands to it, the service worker's headerless answer, or a
main-frame 304 that hands cached HTML to it; a navigation-count difference beyond the driver's rules refuses the
load. The navigation's document and the counted status request never take a cached answer. The side output location
holds a dump for each clock-gate or match-gate refusal, including each discarded repetition's refusal, and a
matching-delta file for each run.

M4 (code-block transient, opt-in): With `--code-block-transient`, the page-load driver adds a MutationObserver
before the page's scripts run, and each load's sample in `pageloads-<label>.json` gains `code_block_transient`, a
record of `timed_out`, `block_count`, `blocks`, `first_paint_ms`, `dcl_ms` and `first_paint_to_highlight_ms`. A block
is a `<code>` element inside a `<pre>` that the page inserts after the observer starts; the metric reads its
children, not its class, because the highlighter (`web/static/js/markdown-render.js`) replaces them with highlighted
markup. `block_count` is the number of blocks the observer saw, including blocks with no token child node. Each entry
of `blocks` has `inserted_ms` (the observer callback time that first sees the block), `token_ms` (the callback time at
which the block first has a token child node — an element child the highlighter writes into it; a block that already
has one at its first callback reads `token_ms` equal to `inserted_ms`) and `delta_ms` (`token_ms` minus
`inserted_ms`); a block with no token child node when the observer stops has `token_ms` and `delta_ms` of `null`, and
`timed_out` is true only when the observer's time bound ended it. The times are read in the callback, not at the
mutation, so each is at or after the event it measures and a delta can exceed the true gap by up to the time between
two callbacks. The observer stops once at least one block is recorded and every recorded block has a token child
node; failing that, it stops 15 seconds after the last block was recorded, or 15 seconds after it started when no
block was recorded — each block the page inserts restarts the 15 seconds, so a page with no code block ends its load
at the later of its settle and that bound. A block the page inserts after the observer stops is not recorded. The
times are on the page's clock, not the NetLog clock, so only `delta_ms` compares with the driver's other timings.
The observer sends nothing over the network; without the flag no observer is added and the record is absent.

The chat rows open the code-block session (`CODE_BLOCK_SESSION` in `dev/improve/page-load/perf-side.sh`), because
the chat page's For you view has no code block. A run stops before its first load when the mock home lacks that
session, and a chat load under the flag whose `block_count` is 0 is an error that stops the run, not a sample. Other
pages keep their counts, including 0.

M4 is a definition change: each row records its kit revision (Evidence), the commit of the kit it was measured with,
and that commit carries the perf.md text the row was measured under. No comparison is made across the commit that
first carries this section: no row measured before it is compared with a row measured after it, on any field,
counted-request lists included. The two sides of a pair both pass `--code-block-transient` or both omit it, so the
observer runs on both sides or on neither. The observer's stop rule changed in kit commit `01385f4e75`, so no row
measured before that commit is compared with one measured after it on `token_ms`, `delta_ms` or
`first_paint_to_highlight_ms`.

## Measurement caveats

- Post-document gap on the chat page's cold loads, explained 2026-12-12: in a cold load over the shaped link, the
  marked script's request reaches the front about 2.5 s after the document's request and its first byte waits about
  1.3 s — a full-size TLS record ahead of about 107 KB of document backlog on the saturated link. The gap moves only
  the script's first-byte time, not when its last byte arrives, so the page-load interval M3 does not carry it; the
  bench holds no change for it. Consequence: the non-blocking marked-script saving estimate (about 0.9 s) assumed
  an idle gap and does not hold on a saturated link, so it is not a candidate unless a round measures it. Whether
  the live Tailscale Serve front uses the same record-size ramp is unmeasured; raise it for a topic that depends on
  second-stream first-byte timing.

## Evidence

The pull request evidence names each metric's before and after values, sample count and change, with enough retained
logs for a reviewer to verify the result. The mock home and host differ from production, so absolute values are
comparable only within one round and do not represent production measurements. The round's retained evidence includes
each timing side's raw measurements, in the side output location.
The pull request cites the side record of each side that produced a figure, as Step 5 of
`$IMPROVE_KIT_DIR/dev/improve/landing.md` sets.
Each row records `kit 修订：<the full 40-character IMPROVE_KIT_REVISION>`. Rows counted under different counting methods
are not compared with each other; a comparison re-measures both sides under the current method. Byte totals of
page-load rows whose kit does not contain `4f3cb5ad00` are not compared with those of later rows, because the request
pairing changed in that commit.

## Expected Outputs
- (none)

## Rewrite goals

In an improve round, skip this section.
A rewrite scan reads the Metric and Scan parts of this section.
When a rewrite scan opened the goal line, the goal line reads the Metric part of this section.
Follow `dev/improve/rewrite-goals.md` for the open-goal check, the scan records and the goal line rules.

### Metric

Two production waits, read read-only from the CharlieBot server host's logs:

- release-to-live: from the start of a release to the first `server_ready` after its switch, in the release switch logs
  of the log directory that `CHARLIEBOT_LOG_DIR` names, and in the server logs that follow them.
  Summarize the releases read by their median.
- remote job wake: from the end of a remote job to its trigger fire, in the server's logs of job end and trigger fire.
  Summarize the wakes read by their mean.

### Scan

A rewrite goal is a user wait in production that a rewrite can make at least ten times shorter, and that the user
waits on in daily use.
The scan ranks the candidates by the Metric part.
A candidate record names the wait, its production value as the Metric part summarizes it, the target at one tenth of
that value, the evidence that the target is reachable, and the log window that the value covers.
