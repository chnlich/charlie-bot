## Goal
Judge every open decision on `{page}` against the user's active choice precedents. Scope: taste-match.
## Source Files
- {page}
## Required Behavior
Read every open decision (`div.fork` without `p.resolved` or class `resolved`) on `{page}` and the injected `Taste index`.
For each domain touched by an open decision, load its full active rows through `charliebot taste query --domain <domain>`.
Judge each listed open decision against those full active rows and assign exactly one category in precedence order:
- `settled-by-taste`: an active reversible precedent answers this decision (whether `{page}` cites it or not); report `mismatch` and name the matching `T<id>`.
- `omitted-taste`: an active precedent applies without settling this decision and `{page}` omits its `T<id>`; report `mismatch` and name the matching `T<id>`.
- `high-consequence`: the decision crosses an Action Boundary that stays with the user; report `confirmed` when `{page}` cites every matching active `T<id>`, or `mismatch` when `{page}` omits any matching active `T<id>`.
- `uncovered`: no active precedent matches this decision; report `confirmed`.
### Open Forks Checked
{open_forks_list}
## Acceptance Tests
- Every listed open decision on `{page}` has one report line in the harness verify format naming the open-decision text, its category, checked domains, and matching `T<id>` (or `none`).
- The final line matches the harness `RESULT:` trailer.
## Expected Outputs
- (none)
## Reviewer Checklist
- The taste-match report is the final output of this task.
## Out of Scope
- Page wording, layout, and factual verification outside choice precedents.
- Modifications to `{page}` or any file.
