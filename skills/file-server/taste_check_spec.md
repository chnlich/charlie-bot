## Goal
Judge every open decision and every settled line on `{page}` against the active choice precedents and the earlier answers.
Scope: taste-match.
## Source Files
- {page}
## Required Behavior
An item is an open decision (`div.fork` without `p.resolved` or class `resolved`) or a settled line (an `li` of `details#settled`).
The sources are the active choice rows and the earlier answers; an earlier answer is an answer the user gave, never one a parent node gave.
Every active row of each domain that may hold the item's mechanism is read in full. `charliebot taste query` prints a whole domain; a tool output longer than about 30,000 characters reaches you only as a 2 KB preview and the path of a saved file, so a row counts as read once its whole line has reached you. A keyword search finds only the rows that share its words.
An active row matches an item when the row's situation contains the step that the item decides.
An active row bears on an item when the row decided another part of the same mechanism at the same point of the flow, as its situation, options and reason show together, in words of its own.
An earlier answer matches an item when it answers the same step.
An item takes the first of these categories that fits:
- `stays-with-user`: the item meets a condition of Action Boundaries in `prompts/master.md` that keeps a question with the user;
  or its matching rows and earlier answers point to different options;
  or the option that `{page}` recommends or settles departs from a matching row, a bearing row or an earlier answer.
- `settled-by-taste`: at least one matching row or earlier answer exists, and all of them point to one option; a bearing row never settles an item.
- `omitted-taste`: an open decision has a matching row that does not settle it, and `{page}` omits that row's `T<id>`.
- `uncovered`: no row or earlier answer matches the item.
Each verdict follows the item's kind:
- open decision: `mismatch` for `settled-by-taste` and `omitted-taste`; for `stays-with-user`, `confirmed` when `{page}` cites every matching active `T<id>` and every bearing active `T<id>` that the recommended or settled option departs from, else `mismatch`, or `mismatch-approval` when the mismatch invalidates a term of the plan's approval object, which the plan-approval skill defines as the sole authority;
  for `uncovered`, `confirmed` when Action Boundaries in `prompts/master.md` keep the decision with the user, and `mismatch` when they let its step proceed directly: the page settles that decision on its recommendation.
- settled line: `confirmed` for `settled-by-taste`; `mismatch` for every other category.
### Allowed Verdicts
A verdict word that this table does not give for an item's kind and category is refused. `unverifiable` is in no row.

| Item | Category | Verdict words |
| --- | --- | --- |
| open decision | settled-by-taste | `mismatch` |
| open decision | omitted-taste | `mismatch` |
| open decision | stays-with-user | `confirmed`, `mismatch`, `mismatch-approval` |
| open decision | uncovered | `confirmed`, `mismatch` |
| settled line | settled-by-taste | `confirmed` |
| settled line | omitted-taste | `mismatch` |
| settled line | stays-with-user | `mismatch` |
| settled line | uncovered | `mismatch` |
### Items Checked
{items_list}
### Earlier Answers
{earlier_answers}
## Acceptance Tests
- Each listed item has one harness verify line `<verdict> | <claim> | <anchor> | <one-line evidence>`.
  `<verdict>` is the line's first field alone, and one of the words that the Allowed Verdicts table gives for the item's kind and category.
  `<claim>` begins with the item's listed tag (`[F1]` for an open decision, `[S1]` for a settled line).
  `<anchor>` holds only its single category, its matching active `T<id>`s, the bearing active `T<id>`s that the recommended or settled option departs from, and earlier-answer tags (`A1`), or `none` after the category.
  `<one-line evidence>` names the step that the item decides, each matching or bearing row and earlier answer with its option, and each considered `T<id>` that neither matches nor bears on the item, with the step its situation lacks.
- `<claim>` and `<anchor>` hold no `|` and no parenthetical note; `<one-line evidence>` is the last field and may hold `|`.
- Write a verdict line only for an item that `### Items Checked` names. An open decision on the page that the list does not
  name already has a lineage verdict that stands, so write no line for it, not even one tagged with its own fork tag.
- The final line matches the harness `RESULT:` trailer.
## Expected Outputs
- (none)
## Reviewer Checklist
- The taste-match report is the final output of this task.
## Out of Scope
- Page wording, layout, and factual verification outside choice precedents and earlier answers.
- Modifications to `{page}` or any file.
