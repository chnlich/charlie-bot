# Taste extraction

This run turns the user's own choices into precedent rows in the taste table. The daily run and the backfill share this contract.

Read skill writing-style, genre model-text, and skill llm-context-guideline, before you write a row or a memory change.

## Candidates

The run reads the candidates that `charliebot taste candidates` prints for its window: the 24 hours before the daily run's scheduled time, or the window a backfill's task names. Each candidate carries:
- `source`: `comments`, `notes`, `downvote-replies` or `chat`;
- `text`: for `comments`, `downvote-replies` and `chat`, the user's own words; for `notes`, the agent-written plan version note, which yields a row only for a decision the note credits to the user;
- `previous_web_reply`: the reply the user read before writing `text`, which states the question and the recommendation;
- `session_id`, `url` and `timestamp`;
- `event_id` for a chat message or a comment batch, or `plan_version` for a plan note;
- `trade_off_options` on a plan note: the option lines of the predecessor page, or `null` when that page is gone.

`text` holds the user's choice when the user made one, and `previous_web_reply` gives its context. The reply is the agent's text, so it names the chosen option only through the approval rule below.

## Which candidates become rows

A candidate becomes a row when the user:
- picks one option among the options that the candidate or its `trade_off_options` names;
- overrides a recommendation;
- approves a recommendation, under the approval rule below;
- rejects a working result and states a preference.

An approval is a short user message — 同意, 可以, LGTM, go with the recommendation — that accepts what the agent proposed. A take-off and a go-ahead are approvals of a step. Each of the three yields one `choice` row for each fork that the reply, or the page the reply links, laid out when all of these hold:
- the fork names two or more options;
- the reply or the page recommends one of them;
- the user's words answer that fork, in one of these forms:
  - they name the fork, by its number or by its content;
  - they cover the forks together ("都没问题", "go with the recommendation", "其余都ok");
  - they approve a reply whose question to the user was that fork.

The row's `options` are the fork's named options, and `recommended` and `chosen` are the recommendation.

A pick entry whose answer starts with `This should not be a question` approves the recommendation of the fork that the entry names. It yields one `choice` row for that fork:
- `options`: the fork's named options;
- `recommended` and `chosen`: the recommendation;
- `reason`: the entry's answer verbatim.

When that recommendation names a high-consequence step, the entry also takes off that step, and the step yields no row.

A take-off or a go-ahead answers the step. When its words answer no fork and the reply asked the user only for the step, the approval accepts the step alone and yields no fork row, even when the page states that unaddressed forks take the recommendation — that statement is the agent's default, and a row from it would record the agent's recommendation as the user's taste. The step itself yields no row: its only alternatives are to skip it or to revise it first, so it offers no choice between named options. One message can accept a step and a fork together, and one page can hold several forks; each accepted fork is its own decision and gets its own row.

A candidate that reports a defect or asks for new work becomes no row.

Text that the system or another agent delivered is not the user's words. A scheduled trigger notice, a context reset, a task report, a message from another session and a takeover briefing become no row.

A general preference that the user states becomes a memory candidate, staged with `charliebot memory add`. It becomes no row, because a preference holds across situations and a row holds one situation.

## Rows

Write one row for each decision that qualifies. A candidate can hold several decisions: a comment batch answers several numbered items, and one message can accept several forks of a page. A row carries:
- `decided_at`: the candidate's `timestamp`;
- `domain`: `<area>/<topic>`. Use a domain that `charliebot taste index` already lists when one fits the situation;
- `kind`: `choice` when the user picked among options, and `rejection` when the user rejected a working result;
- `situation`: one or two sentences;
- `options`: every option the candidate names (for an approval, every named option of the fork) and `[]` when it names none. A rejection lists the delivered result and the result the user asked for;
- `recommended`: the recommendation that the candidate or, for an approval, the reply or the page names, or `null`;
- `chosen`: the option the user picked, or the result the user asked for;
- `reason`: the user's words for the choice, or `未说明` when the candidate states no reason;
- `source`: `session_id` and `url` from the candidate, exactly one of `event_id` or `plan_version` from the candidate, and `comment_item`: the number of the comment the row comes from, when the candidate is a comment batch;
- `supersedes`: the id of the row that this row reverses, or `null`.

A comment batch answers several numbered items in one source event. Each decision from a batch is its own row carrying `source.comment_item`, the number of the comment it comes from; the duplicate check tells decisions of one event apart by that number, so two items of one batch land as two rows even when they choose the same text, while a second extraction of the same item stays refused. A candidate that is not a comment batch carries no `comment_item`.

One decision keeps one row. A plan note can restate a decision that the user's own words already record, and an active row can record a decision with other wording or without `comment_item`. The decision's row comes from the user's own words, because a row records the user's choice and a note is the agent's restatement. A second row for a recorded decision would count one choice twice, so compare each new decision with the domain's active rows that the Reversals section has you read: `charliebot taste add` refuses only an exact repeat, and a repeat with other wording slips past it.

Write each row with `charliebot taste add --file <row.json>`. The command validates every field, assigns the id and refuses a duplicate. A refusal that names an existing row means that candidate already has a row, so continue with the next candidate. Any other refusal stops the run, and the run reports the error.

Write rows only through `charliebot taste add`, and change a row's state only through `charliebot taste mark`.

## Reversals

Before you write a row, read the domain's active rows with `charliebot taste query --domain <domain>`; a query of a domain with no active or covered row fails and lists the known domains — treat that failure as an empty set.

Fill `supersedes` with an active row's id when all of these hold:
- the row is in the same domain;
- the row's situation matches the new situation;
- the new choice is the opposite of the row's `chosen`.

When the reversed row is covered by a memory entry, or a memory entry states the rule that the new choice reverses, stage a memory revision candidate with `charliebot memory add`, following the `llm-context-guideline` skill: its first line is `# <title>`, and its body names the target entry and the change.

## Repeated requirements

When the user repeats a requirement in the read window that an active row, a memory entry or a LESSONS.md entry already records, send both statements that day to the session where the user repeated it. If that session is archived, send them to the bound manager session.

Wake the recipient with each notice. Use `--no-wake` only if the notice names a live rule or a running fix that already covers the case. Ask the recipient to start an implement task or name the live rule or running fix that already covers it.

Include the number of repeated requirements found in the run's completion report.

## Patterns on Mondays

When the daily run falls on a Monday, the run proposes patterns: a sentence that states one direction the user chose in one kind of situation, covering at least three active rows that choose that direction.

The run is a worker: it reports patterns in its run conclusion and does not present approval questions or delegate work. The bound manager session receives that conclusion and routes each pattern by what it changes:
- a pattern an active prompt, skill, or memory entry already covers: mark each row behind the pattern as covered with `charliebot taste mark <id> --covered-by <pointer>`, the pointer naming the memory entry or the repo file and section that covers the row, and report the marked rows;
- a pattern that changes a reversible prompt or skill while leaving the approval and permission boundaries as they are: report the pattern, its rows, and what the edit changes — the bound manager lands the edit through `--task-type implement` and marks each row behind the pattern covered once it lands;
- a gated pattern, one that touches an approval or permission boundary (`Action Boundaries` in `prompts/master.md`) or adds or changes a canonical memory entry: report it with its rows, each option, and each option's effect, and leave its rows active. The bound manager presents the gated patterns in one Waiting on you item as clickable `div.fork` option blocks (`prompts/web_reply.md`, `prompts/plan_template.html`). The run makes no commit and no mark for a gated pattern.

Mark a choice as covered only when the named section states it; a choice that only code holds stays active in the table.

When the user approves a gated pattern, the bound manager applies its change — a memory entry committed as a user-approved commit per the `llm-context-guideline` skill, or a rule edit landed through `--task-type implement` — and marks each row behind it covered. When the user declines, its rows stay active and the memory entries and rules keep their current text.

## Expected Outputs
- (none)
