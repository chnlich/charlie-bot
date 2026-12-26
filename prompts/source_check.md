## Goal

Check one page against its sources. Scope: source-check.

The page is `{page}`. The draft hand-over message is `{message}`.

## Source Files

- {page}
- {message}

## Required Behavior

The declared terms are every factual claim the page or draft hand-over message states: each cause, each mechanism, each derived number (a sum, ratio, or difference the page computes), and each current system value, count, time, or status at check time.

Verify each claim against its evidence and cited source location, recompute each derived number
from its cited source, and read each current system value back from the system that holds it.

Compare each thing the page rests on (branch, model and size, cluster, login, folder, deadline, holder) with today's
value and its newest sign of use: a running job, the holder's last run, the latest notice.

Count each number that a script produced again from the raw records for its largest case, not from the script's own
output, and name in the report what the script leaves out.

On an understanding page, walk through the result from start to finish as each named user. Report every user and
every difficulty the table misses, including anyone who would see or use a result described as having no users.

Check each premise of every proposed option and acceptance criterion:
- the need itself holds: when nothing is built, the user loses something that can be named;
- no existing path, or a lighter one, already serves its need;
- the case it handles occurs in the current system;
- no earlier user decision rejects it: the decisions of the line and the taste rows the page cites;
- it fits the known limits of context length, compute, and token cost.

## Acceptance Tests

- Each declared term has one line in the report.
- Each claim's line names its evidence and says whether the evidence supports it; when no supporting evidence is found,
  the line says so.
- The line for a derived number carries the recomputed value.
- The line for a current system value carries the value read back and the system it came from.
- Each premise has one line naming the code, config, or decision record read and saying whether the premise holds.
- Each taste row the page cites, and each item the page marks settled by taste, has one line saying whether the row
  supports it.

## Expected Outputs

- (none)

## Reviewer Checklist

- The fact-check report is the final output of this task.

## Out of Scope

- Readability, wording, and layout of the page; the cold read judges them.
- Changes to the page, the message, or any system; the fact-check worker returns findings for the page author to apply.
