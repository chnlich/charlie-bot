# Round-four sample timeline

The six sizes in `round4-long-session-699327acea.json` model a warm open on `bench-host` for
`/?session=00000001-0000-4000-8000-000000000001`. The bound set represents the messages already held by the
server before the open. The example sizes below include messages outside the viewport. Each fixture keeps only
the IDs needed to check membership for its inserts.

The last two messages arrive in the same run as the marker. All six sizes settle without a later insert.

- Every inserted node carries a `data-message-id`: the inserted-node count equals the id count at each size.
- Every inserted id is in its size's bound set. That includes the copy paint's 20 to 24 messages and the two completion
  messages at each size.
- The one move after the marker at each size is a scroll of +50 px, or +74 px at 411x830. The judge ignores it.

## Per size

Times are ms from the first paint. Pixels are `from→to`, from the scroll in the completion insert's run. The
completion insert is the one insert after the copy paint, and it is recorded before the marker in the marker's run.

| Size | Paint ms | Marker ms (run) | Completion insert: ms, pixels, message ids, in set | Move after marker (ignored) | Bound set | Verdict |
|---|---:|---|---|---|---:|---|
| 1920x955 | 170.6 | 70.2 (86) | 70.2, 1514→1726 (+212), 2 ids, 2 in set | 3061.8 ms, 1726→1776 (+50) | 4361 | settled |
| 2560x955 | 154.4 | 76.4 (88) | 76.4, 1594→1806 (+212), 2 ids, 2 in set | 3128.1 ms, 1806→1856 (+50) | 4368 | settled |
| 3840x955 | 142.6 | 72.6 (88) | 72.6, 1690→1902 (+212), 2 ids, 2 in set | 3076.0 ms, 1902→1952 (+50) | 4374 | settled |
| 859x826 | 135.4 | 63.4 (88) | 63.4, 2099→2327 (+228), 2 ids, 2 in set | 3056.1 ms, 2327→2377 (+50) | 4380 | settled |
| 954x730 | 165.6 | 70.9 (88) | 70.9, 2379→2591 (+212), 2 ids, 2 in set | 3135.6 ms, 2591→2641 (+50) | 4386 | settled |
| 411x830 | 143.2 | 56.4 (86) | 56.4, 3179→3519 (+340), 2 ids, 2 in set | 3075.6 ms, 3519→3593 (+74) | 4392 | settled |

The copy paint inserted 20, 21, 22, 21, 24 and 23 messages at 1920x955, 2560x955, 3840x955, 859x826, 954x730 and 411x830.
All of them are in each size's bound set. The completion-line events never showed at any size. The freshness mark cleared
between 87 and 405.6 ms after the paint.
