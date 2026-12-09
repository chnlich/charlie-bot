# Round-four long-session first-screen re-recording

The long session `0c7b490e-a5da-4707-81be-0a8fe683be20`, viewed through `/?session=0c7b490e-a5da-4707-81be-0a8fe683be20`,
was re-recorded at the six first-screen sizes on the page and server of commit `699327acea475191ec43c3dcc948c87eb59ec3bd`.
The recording ran on 2026-12-06 (UTC) on host3 under the bench lock, through `trial-side.sh`. Its side exited 0.

The full recording as captured has SHA-256 `147895e76c26288b1490745f58d5011da579025373dc2224903b730bec1d8c27`. The
fixture `round4-long-session-699327acea.json` is that recording compacted for the test: each size keeps its 13 events
unchanged, and its `catch_up_ids` keeps only the bound-set ids those events name (22 to 26 per size, where the table's
"Bound set" column gives the captured set's 5,681 to 5,707). The judge reads `catch_up_ids` only as a set of message ids,
so no verdict changes. Each size names the message ids of the inserted nodes and the bound set `catch_up_ids`, which is
the set of message ids the server held for the session once the relay's runs had ended and right before the warm open.

## Result

The recording did not show the two post-marker inserts that the earlier recording of this build showed. At every
size the catch-up marker is set in the same run as the two-message insert that completes catch-up, so no insert
follows the marker. Every size settles. No `marker before catch-up end` finding is raised.

- Every inserted node carries a `data-message-id`: the inserted-node count equals the id count at each size.
- Every inserted id is in its size's bound set. That includes the copy paint's 20 to 24 messages and the two completion
  messages at each size.
- The one move after the marker at each size is a scroll of +50 px, or +74 px at 411x830. The judge ignores it.

## Per size

Times are ms from the first paint. Pixels are `from→to`, from the scroll in the completion insert's run. The
completion insert is the one insert after the copy paint, and it is recorded before the marker in the marker's run.

| Size | Paint ms | Marker ms (run) | Completion insert: ms, pixels, message ids, in set | Move after marker (ignored) | Bound set | Verdict |
|---|---:|---|---|---|---:|---|
| 1920x955 | 170.6 | 70.2 (86) | 70.2, 1514→1726 (+212), 2 ids, 2 in set | 3061.8 ms, 1726→1776 (+50) | 5681 | settled |
| 2560x955 | 154.4 | 76.4 (88) | 76.4, 1594→1806 (+212), 2 ids, 2 in set | 3128.1 ms, 1806→1856 (+50) | 5687 | settled |
| 3840x955 | 142.6 | 72.6 (88) | 72.6, 1690→1902 (+212), 2 ids, 2 in set | 3076.0 ms, 1902→1952 (+50) | 5692 | settled |
| 859x826 | 135.4 | 63.4 (88) | 63.4, 2099→2327 (+228), 2 ids, 2 in set | 3056.1 ms, 2327→2377 (+50) | 5696 | settled |
| 954x730 | 165.6 | 70.9 (88) | 70.9, 2379→2591 (+212), 2 ids, 2 in set | 3135.6 ms, 2591→2641 (+50) | 5701 | settled |
| 411x830 | 143.2 | 56.4 (86) | 56.4, 3179→3519 (+340), 2 ids, 2 in set | 3075.6 ms, 3519→3593 (+74) | 5707 | settled |

The copy paint inserted 20, 21, 22, 21, 24 and 23 messages at 1920x955, 2560x955, 3840x955, 859x826, 954x730 and 411x830.
All of them are in each size's bound set. The completion-line events never showed at any size. The freshness mark cleared
between 87 and 405.6 ms after the paint.

## Diagnostic re-record without the bound-set reads

To tell the recorder's pre-open bound-set reads (about 29 paged events-route requests per size) apart from run-to-run
timing as the cause, the same build, session, view and six sizes were recorded once more on 2026-12-06 (UTC) on host3
under the bench lock, through a recorder variant that skips the bound-set reads. Every size settled again, with the same
shape as above: the copy paint of 20 to 24 messages, then the two-message completion insert in the marker's run at
48.4 to 94.2 ms from the paint, then no list event. The bound-set reads are therefore not the cause of the difference.

The earlier recording's two post-marker inserts per size, between about 735 and 2430 ms, were run-to-run timing variance
of the page's catch-up delivery: the page sometimes sets the marker while messages the server already held are still on
their way, which is the defect the `marker before catch-up end` finding names, and the recordings on this page caught it
only once.

Host3 side evidence: `~/scripts/20261205_first_screen_rerecord/evidence/round4-pre-20261206T0310Z-try1/`.
