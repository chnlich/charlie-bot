# Improve direction: performance

You run the performance direction of the improve loop.
Follow `$IMPROVE_KIT_DIR/dev/improve/landing.md` for the round protocol.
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
The poor-network bench exposes this limit through its `--lock-wait` contract; an improve round uses 900 seconds.

## Binaries

The before and after servers' binaries follow landing.md's Web page evidence section.

The 0.08 s limit applies only to the Rust unit tests that the pull request adds or changes. Each such test stays within
0.08 s both in the parallel run and when run alone. The pull request evidence reports each such test's alone time.
For every other test in the suite, the repository gate (`dev/check-unit-test-time.mjs`, 0.1 s by default) is the only
time limit.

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
repeats the load in the same browser context, after the warm-up loads. Repeat visit: each repeat-visit sample loads the
page once in a fresh context without measuring it, so the browser stores the responses, and then measures a repeat visit
that reuses those stored responses.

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
Each DevTools request, including the counted status request (the first `/api/sessions/status` request from the
navigation's main-frame loader), pairs with NetLog through its candidates: the NetLog requests with its URL and method
that start no earlier than its DevTools start minus the pairing tolerance, no later than its DevTools end (its
loadingFinished or loadingFailed time) plus the pairing tolerance, and before the next navigation starts when there is
one, with DevTools times corrected by the navigation's clock offset, which is the median of the navigation's raw start
deltas (NetLog begin minus DevTools start, in ms) over its paired requests, the Document included, with each method taken
from NetLog. A URL pairs for the median only when its DevTools and NetLog counts in the navigation's window are equal,
and its requests pair in request order; the Document pairs with its navigation's own NetLog request whatever the counts
of its URL. Requests of a URL whose counts differ still go through the matching below. A navigation passes the clock
gate only with at least three pairs and a median within 2 ms in absolute value; a navigation with fewer pairs stops
the load by name, with its pair count, and one beyond 2 ms stops it too; a DevTools request with no end event refuses
the
load; one candidate pairs whatever its difference, two or more candidates pair only when exactly one has a corrected
difference whose absolute value is below the pairing tolerance (the clock tolerance plus NetLog's 1 ms resolution), and
any other count refuses the load; the status request's end and bytes count as any counted request's do. The side output location holds a dump for each clock or request-start refusal and a
matching-delta file for each run.

Startup latency is the interval from the server's first log timestamp to its first successful HTTP request. Repeat five
runs and summarize them with their median.

Memory reports sampled peak RSS as the largest resident-page count read from `/proc/$CHARLIEBOT_SERVE_PID/statm` at
1 ms intervals during the fixed 200-request workload, converted to KB with the host page size. Capture pre-workload
and post-workload `VmRSS` snapshots from `/proc/$CHARLIEBOT_SERVE_PID/status`, and report `VmHWM` as lifetime context.
Use read-only procfs access and the same method on both sides. Name the method, 1 ms interval and sample counts in the
pull request evidence. The sampled peak can miss spikes shorter than 1 ms.
CPU reports user and system CPU time spent serving those 200 requests. Keep the workload identical between sides.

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
