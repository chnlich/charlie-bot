## Goal
Judge every open decision on `{page}` against the user's active choice precedents. Scope: taste-match.
## Source Files
- {page}
## Required Behavior
Read every open decision (`div.fork` without `p.resolved` or class `resolved`) on `{page}` and the injected `Taste index`.
For each domain touched by an open decision, load its full active rows as the injected `Taste index` directs.
Judge each listed open decision against those full active rows and assign exactly one category in precedence order:
- `settled-by-taste`: an active reversible precedent answers this decision (whether `{page}` cites it or not); report `mismatch` and name the matching `T<id>`.
- `omitted-taste`: an active precedent applies without settling this decision and `{page}` omits its `T<id>`; report `mismatch` and name the matching `T<id>`.
- `high-consequence`: the decision crosses an Action Boundary that stays with the user; report `confirmed` when `{page}` cites every matching active `T<id>`, or `mismatch` when `{page}` omits any matching active `T<id>`.
- `uncovered`: no active precedent matches this decision; report `confirmed` when Action Boundaries in
  `prompts/master.md` keep the decision with the user, and `mismatch` when they let its step proceed directly: the page
  settles that decision on its recommendation.
### Open Forks Checked
{open_forks_list}
## Acceptance Tests
- Each listed open decision has one harness verify line `<verdict> | <claim> | <anchor> | <one-line evidence>`: `<claim>` begins with that decision's listed fork tag (`[F1]`, `[F2]`, …); `<anchor>` holds only its single assigned category and its matching active `T<id>`s, or `none` after the category; `<one-line evidence>` carries the checked domains, the rationale, and any ruled-out or considered `T<id>`s.
- `<claim>` and `<anchor>` hold no `|` and no parenthetical note; `<one-line evidence>` is the last field and may hold `|`.
- The final line matches the harness `RESULT:` trailer.
## Expected Outputs
- (none)
## Reviewer Checklist
- The taste-match report is the final output of this task.
## Out of Scope
- Page wording, layout, and factual verification outside choice precedents.
- Modifications to `{page}` or any file.
