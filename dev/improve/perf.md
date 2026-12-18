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

Rank topics by the user's wait in seconds: page topics use the page-load interval, and GET-route topics use slow-network
transfer time. Byte-class and ratio-class scenarios in the poor-network bench do not rank. The bench's verdict decides
whether a round whose change can affect one of those scenarios takes it as a topic.
The poor-network rule sits in its own section, `## Poor-network scenarios`.

A topic whose target is the first screen (first paint or first message) needs a first-paint metric,
which the bench does not have. Skip such a topic in a round until a kit change adds that metric.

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

Each take of the host's bench lock waits at most 15 minutes. A serve-trial side takes the lock once and waits at most
15 minutes. If a wait expires, the timed-out side takes no measurement. The round reports no result from an incomplete
pair, stops without opening a pull request and names the held bench lock in its stop reason. The next scheduled fire
tries again.
A round does not run the poor-network bench, so the bench's `--lock-wait` is not the round's limit: the round's limit
is `IMPROVE_TRIAL_LOCK_WAIT_SECONDS` (default 900) in `dev/improve/trial-side.sh`. In the bench, `--lock-wait` bounds
the wait for its run lock, which excludes another poor-network run, and each take of the bench lock, which orders the
bench's steps against a side such as this one.

## Binaries

The before and after servers' binaries follow landing.md's Web page evidence section.

A test that the pull request adds or changes stays within 0.1 s both in the parallel run and when run alone. The pull
request's CI run enforces this: the gate (`dev/check-unit-test-time.mjs --touched-base <base sha>`) judges each such
test, in the Rust and the node suites, at 0.1 s alone. The pull request evidence reports each such test's alone time.
For every other test in the suite, the repository gate (`dev/check-unit-test-time.mjs`, 0.15 s alone by default)
is the only time limit: a test whose shortest alone run exceeds 0.15 s fails it, and one between 0.1 s and 0.15 s is
listed as a reminder. The round runs the gate with `CARGO_TARGET_DIR` set to the direction's pinned target directory,
`~/.cache/improve-target/<direction>`, so its builds stay out of the clone's `rust/target`.

## Serving

Each side runs one serve trial against the shared mock home, as landing.md's Web page evidence section sets. The
`$IMPROVE_KIT_DIR/dev/improve/trial-side.sh` entry holds the host's bench lock from trial startup through measurements
and shutdown, because a perf side reports timing. Builds stay outside the lock. The round's scope owns the memory limit;
the trial adds no separate scope.

The mock-home check is a prerequisite for each side; if its server reads outside the shared mock home, stop the round
without using that side's evidence.

The before and after workload uses the same host, fixture, measurement order and load model. A result is reported only
when both sides complete under comparable conditions.

## Measures

Report latency as the median of 50 requests, after 5 warm-up requests. Keep warm-up requests out of warm samples and
keep cold samples representative of first requests. Apply the same sample treatment to both sides.

Search latency covers a common query, a query that matches 200 rows and a rare query against the mock home's
fixed word list. Measure each query with the latency rule above. Keep its background event load separate from the
shared task-tree load, and preserve both workloads between sides.

Cold-query latency represents the first query with server content uncached, without changing the shared mock home.
Take 10 cold samples per round and report their median.

Slow-network page loads run in Chromium over the poor-network bench's shared link profile: the shaping proxy
(`dev/poor-network/proxy.mjs`) in front of the TLS front (`dev/poor-network/front.mjs`). The page-load driver is
`dev/improve/page-load/`. If Chrome, the shaping proxy, the TLS front or a network log is missing on the host, the
driver stops and names the missing part. The round reports that defect instead of substituting another link model or
browser. A load includes the document, its GET API responses and its referenced static files in served order, under
one counting rule: each startup GET counts once; repeats of recurring polls (status, badge) do not count; the first
status request counts; and each URL counts once. Count all response-body bytes received by the client for the counted
requests. The measured pages are the chat page with the largest mock-home session open, that session's events viewer
and the home page. Each page takes 10 cold loads, 5 warm-up loads, 10 warm loads and 10 repeat-visit loads, and
reports the median of each kind.

Cold: each cold sample starts in a new browser context, with no cache and no open connection. Warm: each warm sample
is one session of 15 loads in one browser context. Loads 0 to 4 are the warm-up loads. Loads 5 to 14 are the measured
warm loads. The warm median is the median of the measured warm loads, loads 5 to 14. Loads 0 and 1 are warm-up loads
that stay out of the warm median. Repeat visit: each repeat-visit sample loads the
page once in a fresh context without measuring it, so the browser stores the responses. Then the sample waits until the
page shell of the running release is stored: the page reports its warm and its on-demand store, the same condition as
the poor-network warm. A page that carries no shell has no wait. The wait runs outside the measured load and is recorded
as `shell_wait_ms` (null for a page with no shell); a shell not stored within 300 seconds refuses the repetition, with a
message that names the shell. Only after that does the sample measure a repeat visit that reuses those stored responses.
This start condition is a definition change: a repeat row measured before it started its measured load as soon as the
first load's files arrived, so no repeat row measured before it is compared with one measured after it.

Clock refusals: the clock check of each sample runs right after that sample's session, outside every measured time. A
sample that the clock gate (M3) refuses is discarded and measured again from its start state, so each row keeps its full
sample count. The discarded unit is the smallest one whose repetition keeps the row's meaning:

- cold: the cold session, one load in a new browser context;
- repeat visit: both loads of the repetition, its unmeasured load and its measured load, in a new context, with the
  shell wait;
- warm: the whole warm session of 15 loads, in a new browser context. The warm row shares one browser for all its loads,
  and its measured loads 5 to 14 are read by their position in that session's NetLog. A single warm load is not the
  unit: measured again inside the same browser, the retry would leave loads 5 to 14 still holding the refused load,
  and measured in a new browser it would have no warm-up before it.

Each row discards at most as many repetitions as it has samples: 10 for cold, 10 for repeat visit, and 10 discarded warm
sessions for the warm row, which has 10 measured loads. Each preload-pair repeat leg has its own bound of 10 discards. A
refusal past the bound stops the side with the clock gate's message, as before. A count refusal, a match refusal and
every other error are not measured again: they stop the side as before.

The side output reports each row's discards: `cold_discarded`, `warm_discarded` and `repeat_discarded` on the
PAGELOAD line, and `discarded` on each PRELOAD_LEG line. Each count is 0 when nothing was discarded. When a count is not
zero, the line also has `<name>_offsets_ms`, where `<name>` is the count's field name, giving each discarded
repetition's refused offsets: repetitions are separated by `;`, and the navigations of one repetition by `,`. The JSON
series carry each row's discards as `discarded`. A discarded attempt keeps its NetLog file, named with its attempt
number (`-retry<n>`), and its gate dump.

M1 (idle voice prefetch): The idle voice prefetch is the page's requests for its voice module's static files after the
load event. It does not count toward the page-load interval that M3 defines. Each round row reports the idle voice
prefetch's bytes and time separately, as background cost. Any request that the user does not wait for stays out of the
page-load interval.

M2 (cacheability candidates): A candidate that changes cacheability is measured with the same page-load interval on both
visits: its cold load in a new context, and its repeat-visit load, which reuses the responses that the browser stored on
the earlier visit. The candidate passes only when both its cold load and its repeat-visit load are no worse than the
baseline. A gain on one visit never offsets a regression on the other.

M3 (page-load interval): The page-load interval measures when the page finishes loading over the slow link. A load's
page-load interval is the wall-clock length from the start of its navigation to the final response byte of the counted
requests: time that two or more requests share counts once, so concurrent requests never add up, and idle gaps count.
Each side computes the interval of each load from its own browser netlog, by the same method. A navigation has exactly
one document: the response that answers its main-frame navigation, whether a network 200 HTML, a 200 HTML fetched by a
service worker and handed to the navigation, the service worker's headerless answer, or a main-frame 304 that hands
cached HTML to it (zero network body bytes); a navigation-preload 204 and other service-worker fetches are never
documents. The interval starts when the browser sends the first request for the navigation, which is the navigation
request itself or a navigation preload sent with it; later requests fetched by a service worker do not set the start.
In the preload-off leg only, a navigation that the service worker served without any document request counts as a
navigation: DevTools reports it, NetLog holds no request for its document in its window, and its document response came
from the service worker, with a finished, unfailed end and a status of 200 or 304. Its document has zero wire bytes and
no NetLog timing, and the output marks it (`served_without_request=1`), so a reader tells its zero bytes from a measured
document. Its other requests pair and count as before. Any other navigation-count difference refuses the load, and the
preload-on leg never takes this rule.

A counted request has no full NetLog answer when the first NetLog request for its URL in the navigation that pairs with
a DevTools request from the navigation's main-frame loader has no status, or when no such NetLog request exists. Such a
request counts with zero network body bytes when the first DevTools request for its URL from that loader, by DevTools
start, reports one of these kinds of answer:

- a service worker answer: `fromServiceWorker` is set;
- a Cache Storage answer: `serviceWorkerResponseSource` is `cache-storage`;
- a memory-cache hit: it is neither of the two answers above, `servedFromCache` is set, and `fromDiskCache` is not set.

Each kind of answer needs all of these:

- `finished` is set;
- `failed` is not set;
- the request has an end time; and
- its status is 200 or 304.

The service worker and Cache Storage answers do not check `servedFromCache` or `fromDiskCache`. A disk-cache hit does
not count as a memory-cache hit, because its read leaves a NetLog entry.

Its begin and end are DevTools' times on the NetLog clock, under the navigation's clock offset. A counted request whose
DevTools request fails a check refuses the load at the match gate. That refusal names each failing flag. A counted
request that passes the checks with a status other than 200 or 304 refuses the load. That refusal names the status. A
counted request with no full NetLog answer and no DevTools request from the navigation's main-frame loader is answered
by the first NetLog request for its URL in the navigation that no DevTools request of any loader observes, which must
end and answer 200 or 304. When no such NetLog request exists, the load is refused, and that refusal names the path and
no flag. The navigation's document and the counted status request never take a cached answer. The status request
refuses the load when it has no NetLog pair. The idle voice prefetch's paths follow the same rule.

Each DevTools request from the navigation's main-frame loader, including the counted status request (the first
`/api/sessions/status` request from that loader), pairs with NetLog through its candidates. The pairing tolerance is
3 ms: the clock tolerance of 2 ms plus NetLog's 1 ms resolution.

The candidates of a DevTools request are the NetLog requests with its URL and method that meet all three of these
conditions, with its DevTools times corrected by the navigation's clock offset:

- they start no earlier than its DevTools start minus the pairing tolerance;
- they start no later than its DevTools end (its loadingFinished or loadingFailed time) plus the pairing tolerance;
- they start before the next navigation starts, when there is one.

A NetLog request is not a candidate when its REQUEST_ALIVE end event carries a negative `net_error` and it has no
HTTP_TRANSACTION_SEND_REQUEST event, even if it meets all three conditions above.

A main-frame loader DevTools request with no end event refuses the load at the match gate (the check of request
matching) when the matching computes its candidates.

The navigation's own clock offset is the median of the raw start deltas over its median pairs, where a raw start delta
is the NetLog begin minus the DevTools start, in ms. The median pairs are the Document's pair and the pairs of each URL
whose count of main-frame loader DevTools requests equals its count of NetLog requests in the navigation's window. The
Document's pair is its navigation's own NetLog request, whatever the counts of its URL. For each such URL, its k-th
DevTools request pairs with its k-th NetLog request, in request order. Each median pair takes its method from NetLog.
Requests of a URL whose counts differ still go through the matching below.

The pooled clock offset of a netlog file is the median raw start delta over every median pair of every navigation in
that file, because the navigations of one netlog share one browser process. A navigation with at least three median
pairs keeps its own offset as its clock offset. A navigation with fewer than three median pairs takes the pooled offset
as its clock offset, and the side output marks which offset each navigation used, with the pooled pair count.

The clock gate, the check of each navigation's clock offset, passes a navigation with at least three median pairs only
when its own offset is within 2 ms in absolute value. A navigation with fewer than three median pairs passes only when
all of these hold: the pooled pair count is at least three; the pooled offset is within 2 ms in absolute value; and each
of its own median pairs has a raw start delta within 3 ms (the pairing tolerance) of the pooled offset. Any failed
condition refuses the navigation's repetition, with the numbers that failed. The side discards that repetition and
measures it again within the bounds in the Measures section; a refusal past those bounds stops the side by name.

A candidate's corrected difference is its NetLog begin minus its DevTools start, minus the navigation's clock offset, in
ms. A DevTools request pairs by its number of candidates:

- no candidate: it has no pair;
- one candidate: it pairs with that candidate, whatever its corrected difference;
- two or more candidates: the start-order rule decides its pair.

The start-order rule uses the group: the navigation's main-frame loader requests with the same URL and method as the
DevTools request, including that request. The group's DevTools requests are in start order (by DevTools start; equal
starts keep the trace's event order), and the group's candidates are the union of each member's candidates, in start
order (by NetLog begin; equal begins by source id). When the DevTools count and the candidate count are equal, the k-th
DevTools request pairs with the k-th candidate, and each such pair must be one of its DevTools request's candidates, so
the candidate window bounds it. Unequal counts make the span pair nothing: none of its DevTools requests gets a pair,
the span's reason names the URL, both counts and each corrected difference, and the load goes on. The span's byte total
and interval times still count. A pair that is not a candidate pair refuses the load at the match gate; the refusal
names the URL and both counts with each corrected difference, and a pair outside the candidate window is named with
that window.

The candidates of the group include a NetLog request of another loader that lies in the window, because NetLog names no
loader. Such a request is part of the group total, so it moves the total when it lies in a span. Rows measured under the
close rule had a different group total: do not compare them with this definition.
Against the close rule the held cases move by +bytes(204) (+bytes(206) in 0605Z-repeat-9), the other-loader request,
which is why those rows are not compared.

The held cases of the pair-record fixtures (captures 20261205T0317Z and 20261205T0605Z) have these group totals. The old
total is the origin/main candidate group (`candidatesOf` with the window rule); the new total is the branch group
(`candidatesOf` with the abandoned-attempt rule). Both are taken on the same NetLog requests and DevTools trace, by a
read-only unit-level node replay on host3 with no window, bench lock, server or browser. The fixtures keep no byte
field, so no byte total is computed. The signed move is the new total minus the old total: it is exactly 0 when both
groups have the same members, whatever their bytes. In all four cases the members are the same, so each move is 0.

| Case | Old group | New group | Old total | New total | Move (bytes) | Explaining request |
|---|---|---|---|---|---|---|
| 0605Z-warm-0-nav1 | 193, 204 | 193, 204 | not computed | not computed | 0 | none |
| 0605Z-repeat-9-nav1 | 195, 206 | 195, 206 | not computed | not computed | 0 | none |
| 0317Z-repeat-3-nav1 | 193, 204 | 193, 204 | not computed | not computed | 0 | none |
| 0317Z-repeat-6-nav1 | 193, 204 | 193, 204 | not computed | not computed | 0 | none |

Group cells list NetLog source ids. The other-loader requests lie in each span (NetLog requestType `other`, GET `/`):
204 in three cases and 206 in 0605Z-repeat-9-nav1. Both groups include them, so they count in both totals and explain
no move. The document's pair does change in all four cases: under the old rule it is the group's first request (193 or
195); under the new rule the span pairs nothing, with the reason `1 DevTools requests and 2 netlog candidates, so the
counts differ`. That change removes the document's pair without changing the group. The bytes that the pair carried are
not computed.

A navigation whose document has one DevTools request of its URL but two NetLog candidates pairs nothing, and its
unpaired reason reads `<document URL> GET in navigation 1: 1 DevTools requests and 2 netlog candidates, so the counts
differ`. The second candidate is another loader's request in the document's window. The loader-scope tests in
`netlog-page-load-interval.test.mjs` place a second NetLog request of the document's URL in the document's own window,
and they assert that span reason; the load goes on.

An abandoned attempt is a NetLog request that ended with no status and no body bytes. When the pairing above picks one
for a DevTools request, the DevTools request pairs with a later NetLog request instead, if all of these hold:

- the later request has the same URL and method, and its NetLog begin minus the navigation's clock offset lies between
  the DevTools request's start and end;
- it is the only such request in that span;
- its status is the status that DevTools reports for the DevTools request; and
- no other DevTools request of the same URL and method can own it, so that two fetches never pair with one attempt: no
  request of the navigation's loader has it as a candidate, and no request of another loader spans it (a request of
  another loader that never ended spans it from its start on).

The abandoned attempt's body bytes, when it has any, count as wire bytes of the load, and the sample's
`abandoned_attempt_pairs` field counts such pairs. Every other case keeps the pairing above and refuses the load at the
match gate: no later attempt, two or more later attempts, a different status, or no DevTools status. The 3 ms and 2 ms
tolerances do not change. The rule is `dev/improve/page-load/abandoned-attempt.mjs`.

Why one URL has two NetLog attempts, in the recorded font case (aa-B1 cold load 0, a Fira Code woff2): both attempts
are candidates, because both begin before the DevTools end. The first is an abandoned attempt, and the second, which has
a status, replaces it: the first leaves the count, so the second is the only candidate and pairs with the DevTools
request. The first begins 0.31 ms after the DevTools start. Its events are the request's begin, a
URL_REQUEST_START_JOB begin, an HTTP_CACHE_OPEN_OR_CREATE_ENTRY that ends with net error -2, and URL_REQUEST_START_JOB
and REQUEST_ALIVE that end with net error -400. It has no HTTP transaction, no response headers and no body. The second
begins 140.31 ms after the DevTools start, outside the tolerance. Its events are a cache entry created,
HTTP_STREAM_REQUEST, HTTP_TRANSACTION_SEND_REQUEST, HTTP_TRANSACTION_READ_RESPONSE_HEADERS with the 200, a cache write,
HTTP_TRANSACTION_READ_BODY with URL_REQUEST_JOB_FILTERED_BYTES_READ, and REQUEST_ALIVE's end, all inside the DevTools
span. The NetLog holds no restart, retry or cache-writer handover event and does not name the component that issued the
second request. The file therefore shows that the first attempt ended at the cache lookup and that a second fetch went
to the network; it does not show why the second fetch was issued.

The status request's end and bytes count as any counted request's do. The side output location holds a dump for each
clock gate or match gate refusal, including each discarded repetition's refusal, and a matching-delta file for each
run. Each dump records the tolerance its gate applies as
`tolerance_ms`: 3 ms for the match gate and 2 ms for the clock gate.

Startup latency is the interval from the server's first log timestamp to its first successful HTTP request. Repeat five
runs and summarize them with their median.

Memory reports sampled peak RSS as the largest resident-page count read from `/proc/$CHARLIEBOT_SERVE_PID/statm` at
1 ms intervals during the fixed 200-request workload, converted to KB with the host page size. Capture pre-workload
and post-workload `VmRSS` snapshots from `/proc/$CHARLIEBOT_SERVE_PID/status`, and report `VmHWM` as lifetime context.
Use read-only procfs access and the same method on both sides. Name the method, 1 ms interval and sample counts in the
pull request evidence. The sampled peak can miss spikes shorter than 1 ms.
CPU reports user and system CPU time spent serving those 200 requests. Keep the workload identical between sides.

M4 (code-block transient, opt-in): With `--code-block-transient`, the page-load driver adds a MutationObserver before
the page's scripts run, and each load's sample in `pageloads-<label>.json` gains `code_block_transient`, a record of
`timed_out`, `block_count`, `blocks`, `first_paint_ms`, `dcl_ms` and `first_paint_to_highlight_ms`. A block is a
`<code>` element inside a `<pre>` that the page inserts after the observer starts. `block_count` is the number of blocks
the observer saw, including blocks with no token child node. Each entry of `blocks` has three fields:

- `inserted_ms`: the `performance.now()` time of the observer callback that first sees the block.
- `token_ms`: the callback time at which the block first has a token child node, an element child that the highlighter
  writes into it.
- `delta_ms`: `token_ms` minus `inserted_ms`, in milliseconds.

The product's highlighter (the deferred flush in `web/static/js/markdown-render.js`) replaces the block's children with
the highlighted markup and leaves its class alone, so the metric reads children, not the class. The parse first writes
the block as escaped plain text, so only an element child counts as a token. A highlight result with no element leaves
its block without a token child node.

The chat rows open the code-block session (`CODE_BLOCK_SESSION` in `dev/improve/page-load/perf-side.sh`), because the
chat page's For you view has no code block. A run stops before its first load when the mock home lacks that session. A
chat load under the flag whose `block_count` is 0 is an error that stops the run, not a sample. Other pages keep their
counts, including 0.

The times are read in the callback, not at the mutation, so each is at or after the event it measures. A delta can
exceed the true gap by up to the time between two callbacks. A block that already has a token child node at its first
callback has `token_ms` equal to `inserted_ms`.

A block with no token child node when the observer stops has `token_ms` and `delta_ms` of `null`, not a number. The
observer stops as soon as at least one block is recorded and every recorded block has a token child node. Failing that,
it stops 15 seconds after the last block was recorded, or 15 seconds after it started when no block was recorded.
`timed_out` is true only when the 15 seconds ended it. A page with no code block runs the observer to the 15 seconds, so
with the flag such a load ends at the later of its settle and 15 seconds after the observer started. Each block the page
inserts restarts the 15 seconds, so the observer can run past 15 seconds after it started. A block that the page inserts
after the observer has stopped is not recorded. The times are on the
page's clock, not the NetLog clock, so only `delta_ms` compares with the driver's other timings. The observer sends
nothing over the network. Without the flag, no observer is added and the record is absent.

With the flag, each load's page clock is also written when its navigation ends, before the load's check runs: the record
goes to `page-clock-<netlog file name>-nav<N>.json` in the side output directory, where N is the navigation's index in
its session. A load whose check then refuses keeps its page-clock values there. The side still exits 1 and writes no
row.

M4 is a definition change, because `code_block_transient` is a new sample field. Each row records its kit revision
(Evidence), the commit of the kit it was measured with, and that commit carries the perf.md text the row was measured
under. No comparison is made across the commit that first carries this section: no row measured before it is compared
with a row measured after it, on any field, counted-request lists included. The two sides of a pair both pass
`--code-block-transient` or both omit it, so the observer runs on both sides or on neither.

The stop rule above replaced the 15 seconds counted from the observer's start for a page with blocks. Under the earlier
rule a block that highlighted after 15 seconds read `token_ms` null with `timed_out` true. So no row measured before the
commit that adds the rule is compared with one measured after it on `token_ms`, `delta_ms` or
`first_paint_to_highlight_ms`.

## Measurement caveats

- Post-document gap on the chat page's cold loads. Date: 2026-12-12.
  - Gap: in all 10 cold loads of round 20261212T1005Z (before side), the marked script's request starts before the
    chat document ends. From the document's last body byte (`URL_REQUEST_JOB_BYTES_READ`) to the script's first body
    byte (`URL_REQUEST_JOB_BYTES_READ`), the gap is 1322 to 1406 ms (1401 to 1406 ms in 9 loads, 1322 ms in 1). From
    the document's NetLog request end (`REQUEST_ALIVE`) to the script's response headers, the gap is 1319 to 1323 ms.
    The script waits about 8.9 s (8850 to 8906 ms) from request start to first body byte (8849 to 8904 ms to response
    headers).
  - Bytes: in each of the 10 cold loads of round 20261212T1005Z (before side), the socket reads 16 to 18 chunks,
    16.4 to 17.5 KB in total, inside the window (about 12.4 KB/s over the window). `socket_gap_bytes.py` prints
    19 to 22 entries and 32.9 to 34.0 KB for the same window, but it also adds the decrypted TLS payload of those
    bytes (`SSL_SOCKET_BYTES_RECEIVED`, 16.5 KB in every load), so that total counts them twice. The script's first
    HTTP/2 data frame (16,375 bytes of payload) arrives inside the window in all 10 loads. The request receives no
    body bytes (`URL_REQUEST_JOB_BYTES_READ`) until the first byte at the end of the window.
  - Live check: unshaped, four cold loads per path, in the probe rows `live_front_probe_serve.tsv` and
    `live_front_probe_local.tsv` in the perf manager session's records. Over Tailscale Serve (HTTP/2, concurrent), the
    script's first byte arrives 1.6 to 14.0 ms after its request, before the document finishes (document totals 67 to
    426 ms). Over local HTTP/1.1, the script reuses an open connection in every load, and its first byte arrives 0.9 to
    1.0 ms after its request; the rows record no request start times, so they do not show when the script's request
    starts relative to the document end.
  - Status: explained. Cause, from the front's trace of a cold load (kit worker 31dd1482):
    - The marked request reaches the front about 2.5 s after the document's request. The server answers in under 1 ms.
    - The front writes the script's first TLS record at once. The record is full size: its HTTP/2 DATA frame carries
      16,375 bytes, which with the 9-byte frame header is 16,384 bytes of plaintext. The TLS record-size ramp is per
      connection, and the document already raised it to full size.
    - The shaped link is first-in-first-out, with about 107 KB of document backlog ahead of the script. The link stays
      saturated for the whole time.
    - The browser reads no HTTP/2 frame until its TLS record is complete. The script's first byte therefore waits about
      1.3 s, the time 16 KB takes at 12.5 KB/s.
  - Bench hold: the gap moves only the script's first-byte time, not when its last byte arrives. The page-load interval
    M3 (to last byte) does not carry the gap, and the rows stay as they are. No bench change is needed; kit item k94
    closed as explained.
  - Consequence: the non-blocking marked-script saving estimate (about 0.9 s) assumed an idle gap. It does not hold on a
    saturated link, so it is not a candidate unless a round measures it. Whether the live Tailscale Serve front uses the
    same record-size ramp is unmeasured. Raise it for a topic that depends on second-stream first-byte timing.
  - Data: before-side netlogs in `evidence/20261212T1005Z/side-output-20261212T103611Z-Bg1u33/`, files
    `netlog-before-chat-cold-0.json` to `netlog-before-chat-cold-9.json`; after-side netlogs in
    `evidence/20261212T1005Z/side-output-20261212T105715Z-XQJzfR/`, files `netlog-after-chat-cold-0.json` to
    `netlog-after-chat-cold-9.json`, and the probe rows named above.

## Evidence

The pull request evidence names each metric's before and after values, sample count and change, with enough retained
logs for a reviewer to verify the result. The mock home and host differ from production, so absolute values are
comparable only within one round and do not represent production measurements. The round's retained evidence includes
each timing side's raw measurements, in the side output location.
The pull request cites the side record of each side that produced a figure, as Step 5 of `$IMPROVE_KIT_DIR/dev/improve/landing.md` sets.
Each row records `kit 修订：<the full 40-character IMPROVE_KIT_REVISION>`. Rows counted under different counting methods
are not compared with each other; a comparison re-measures both sides under the current method.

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
