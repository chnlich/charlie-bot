## Goal

Check one page against its sources before the user relies on it. Scope: source-check.

The page is `{page}`. The draft hand-over message is `{message}`. The session that made the page is `{session}`;
`charliebot session dialog --session {session} --from user` prints the user's words.

## Source Files

- {page}
- {message}

## Required Behavior

The page's words are the claim under check. The evidence is the raw data, logs, scripts, code, job records and messages
behind it; read it yourself, and look past the sources that the page or this spec names.

First judge what the user acts on: the main conclusion, each headline number, and each decision or next step that the
page puts to the user.
- It answers what the user asked, about the thing that the user meant. The user's own words show both, and also what the
  user has already answered or chosen.
- The evidence carries it as strongly as the page words it, and each headline number comes out again from the raw
  records.
- The method is fair: what was compared, under which conditions, over which sample, and what the filter, the script or
  the page's own conditions leave out.
- No other explanation, cost, missed limit or blocker in the sources changes the advice. Name each one that the page
  leaves out.

Then check the other facts: each cause, each derived number (recomputed from its source), and each current system value
(read back from the system that holds it). For each thing the page rests on (branch, model and size, cluster, login,
folder, deadline, holder), compare its newest sign of use with the page.

On an understanding page, walk through the result from start to finish as each named user. Report every user and
every difficulty the table misses, including anyone who would see or use a result described as having no users.

Check each premise of every proposed option and acceptance criterion:
- the need itself holds: when nothing is built, the user loses something that can be named;
- no existing path, or a lighter one, already serves its need;
- the case it handles occurs in the current system;
- no earlier user decision rejects it: the decisions of the line and the taste rows the page cites;
- it fits the known limits of context length, compute, and token cost.

## Acceptance Tests

- The report has one line, in the verify report format, for each claim, premise, cited taste row or item settled by
  taste that is wrong or that no source supports; an omission is a `mismatch` on the claim that it changes.
- The lines on the main conclusion, the headline numbers and the decisions come first, most important first. The
  evidence of each opens with `verified` or `suspected`, then says what is right instead and names the file and line,
  the record, or the recomputed number.
- After the lines, one short list names what was checked and holds, and what could not be read. The report ends with the
  result trailer.

## Expected Outputs

- (none)

## Reviewer Checklist

- The fact-check report is the final output of this task.

## Out of Scope

- Readability, wording, and layout of the page; the cold read judges them.
- Changes to the page, the message, or any system; the fact-check worker returns findings for the page author to apply.
