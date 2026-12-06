# Round-four long-session first-screen re-measurement

The 699327acea page build settled at all six first-screen sizes. No visible move was recorded after first paint and
before the completion marker. The real 859x826 recording contains three scroll moves after the marker; the judge ignores
them.

The page tree and server binary came from commit `699327acea475191ec43c3dcc948c87eb59ec3bd`. The long session was
`0c7b490e-a5da-4707-81be-0a8fe683be20`, recorded through the view `/?session=0c7b490e-a5da-4707-81be-0a8fe683be20` on
host3. `trial-side.sh` held the bench lock for the serve trial. The trial passed its run-wait check and stopped with no
child processes remaining.

The marker time is relative to first paint. Its run is the MutationObserver callback that recorded the marker attribute
change. The pre-marker column lists moves after first paint; paint-run scrolls are the initial position and do not count.

| Size | Marker event | Moves before marker | Judge |
|---|---:|---|---|
| 1920x955 | 66.6 ms, run 88 | none | settled, 0 changes |
| 2560x955 | 69.6 ms, run 88 | none | settled, 0 changes |
| 3840x955 | 69.7 ms, run 88 | none | settled, 0 changes |
| 859x826 | 98.6 ms, run 90 | none | settled, 0 changes |
| 954x730 | 34.8 ms, run 88 | none | settled, 0 changes |
| 411x830 | 49.9 ms, run 88 | none | settled, 0 changes |

The recorder captured these visible moves after the marker. Each insert was followed by its scroll in the same run; the
last scroll in each row is the tray re-pin. Times are relative to first paint, and pixel deltas are `to - from`.

| Size | Post-marker moves ignored |
|---|---|
| 1920x955 | 1901.6 ms: insert 1, scroll 1514→1620 (+106 px); 2429.4 ms: insert 1, scroll 1620→1726 (+106 px); 2575.4 ms: scroll 1726→1776 (+50 px) |
| 2560x955 | 837.1 ms: insert 1, scroll 1594→1700 (+106 px); 1305.4 ms: insert 1, scroll 1700→1806 (+106 px); 1491.2 ms: scroll 1806→1856 (+50 px) |
| 3840x955 | 757.3 ms: insert 1, scroll 1690→1796 (+106 px); 1219.6 ms: insert 1, scroll 1796→1902 (+106 px); 1365.9 ms: scroll 1902→1952 (+50 px) |
| 859x826 | 770.3 ms: insert 1, scroll 2099→2205 (+106 px); 1228.5 ms: insert 1, scroll 2205→2327 (+122 px); 1372.7 ms: scroll 2327→2377 (+50 px) |
| 954x730 | 735.0 ms: insert 1, scroll 2379→2485 (+106 px); 1176.7 ms: insert 1, scroll 2485→2591 (+106 px); 1317.3 ms: scroll 2591→2641 (+50 px) |
| 411x830 | 789.9 ms: insert 1, scroll 3179→3349 (+170 px); 1206.6 ms: insert 1, scroll 3349→3519 (+170 px); 1371.4 ms: scroll 3519→3593 (+74 px) |

Recording: `dev/improve/fixtures/ux-first-screen/round4-long-session-699327acea.json` (SHA-256
`fb66b34ee5bdb753567e7f7e6854ff8e43898813844953ed800e85f1dc78fc0d`). The host3 source is
`~/scripts/20261205_first_screen_marker/evidence/round4-long-session-699327acea.json`.

Host3 side evidence: `~/scripts/20261205_first_screen_marker/evidence/serve-round4-long-session/side-output-20261206T004048Z-haP6PQ/trial-20261206T004048.879816494Z`.
