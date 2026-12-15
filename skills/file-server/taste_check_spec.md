## Goal
Judge every open decision and every settled line on `{page}` against the active choice precedents and the earlier answers.
Scope: taste-match.
## Source Files
- {page}
## Required Behavior
An item is an open decision (`div.fork` without `p.resolved` or class `resolved`) or a settled line (an `li` of `details#settled`).
The sources are the active choice rows and the earlier answers; an earlier answer is an answer the user gave, never one a parent node gave.
An active row matches an item when the row's situation contains the step that the item decides.
An earlier answer matches an item when it answers the same step.
An item takes the first of these categories that fits:
- `stays-with-user`: the item meets a condition of Action Boundaries in `prompts/master.md` that keeps a question with the user;
  or its matching rows and earlier answers point to different options;
  or the option that `{page}` recommends or settles departs from a matching row or earlier answer.
- `settled-by-taste`: at least one matching row or earlier answer exists, and all of them point to one option.
- `omitted-taste`: an open decision has a matching row that does not settle it, and `{page}` omits that row's `T<id>`.
- `uncovered`: no row or earlier answer matches the item.
Each verdict follows the item's kind:
- open decision: `mismatch` for `settled-by-taste` and `omitted-taste`; for `stays-with-user`, `confirmed` when `{page}` cites every matching active `T<id>`, else `mismatch`;
  for `uncovered`, `confirmed` when Action Boundaries in `prompts/master.md` keep the decision with the user, and `mismatch` when they let its step proceed directly: the page settles that decision on its recommendation.
- settled line: `confirmed` for `settled-by-taste`; `mismatch` for every other category.
### Items Checked
{items_list}
### Earlier Answers
{earlier_answers}
## Acceptance Tests
- Each listed item has one harness verify line `<verdict> | <claim> | <anchor> | <one-line evidence>`.
  `<verdict>` is the line's first field alone, one of `confirmed`, `mismatch`, `mismatch-approval`, `unverifiable`.
  `<claim>` begins with the item's listed tag (`[F1]` for an open decision, `[S1]` for a settled line).
  `<anchor>` holds only its single category, its matching active `T<id>`s and earlier-answer tags (`A1`), or `none` after the category.
  `<one-line evidence>` names the step that the item decides, each matching row or earlier answer with its option, and each considered `T<id>` that does not match, with the step its situation lacks.
- `<claim>` and `<anchor>` hold no `|` and no parenthetical note; `<one-line evidence>` is the last field and may hold `|`.
- The final line matches the harness `RESULT:` trailer.
## Expected Outputs
- (none)
## Reviewer Checklist
- The taste-match report is the final output of this task.
## Out of Scope
- Page wording, layout, and factual verification outside choice precedents and earlier answers.
- Modifications to `{page}` or any file.
