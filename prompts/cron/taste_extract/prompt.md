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

When a new choice retires a branch, tool or other name, search the active rows of every domain for that name and supersede each row that still relies on it.

When the reversed row is covered by a memory entry, or a memory entry states the rule that the new choice reverses, stage a memory revision candidate with `charliebot memory add`, following the `llm-context-guideline` skill: its first line is `# <title>`, and its body names the target entry and the change.

## Repeated requirements

One judge call, made as in the next section, finds each wish that the user repeats. When the config sets no `backends.calls.judge`, the run skips the call and its report says that it was skipped. Its system prompt is:

> You compare what a user wrote to their agents in one day with everything that is already recorded about the user's wishes. You report repeated wishes exactly, with verbatim quotes.

Its task file is the output of `charliebot taste repeat-input --since <window-start> --until <window-end>`, followed by the request below. The output holds these texts, each with an id, as they stood when the window opened: the files of `prompts/` except the cron prompts, the skills writing-style, plan-approval, file-server, feishu, slack and project, every memory entry, and the `chosen` and `reason` of each row of the last 90 days. Then come the user's messages of the window, with or without a row.

> # Request
>
> A wish that the user states a second time becomes a rule that day. A wish says how work is to be done beyond the case at hand: a preference, a requirement, a way of working, the language, length, sources or model for a kind of work, or a correction or refusal whose reason holds for the next case. It counts in any form, also inside an order; "again", "before" or "I said" marks one even in a question or a defect report. Approvals, choices among offered options, questions for information, new orders and edits of one text are no wishes.
>
> Go through the messages of the day one by one. Name each wish that an earlier text already states, with its candidate ids, one general sentence and verbatim quotes from every such text. Two texts state the same wish when an agent that had followed the earlier one would have met the later one. The first statement in the window is an earlier text for a later one. When the user says that they said it before, name the wish even when you find no earlier text, with an empty `earlier` list.
> Answer in JSON only: {"repeats": [{"messages": ["<id>"], "quote": "<verbatim>", "wish": "<one general sentence>", "earlier": [{"id": "<id>", "quote": "<verbatim, at most 150 characters>"}], "sure": "high" or "low"}]}

The completion report lists every repeat, `high` and `low`, with its verbatim quotes, `messages`, the `session_id` and `event_id` of each message, `wish`, and the id and quote of each earlier text, or the error when the call fails. A message id is the start of the candidate's `event_id`. The bound manager session acts on the list that day, so the run wakes a session itself only when that session's work in flight is going wrong against the wish.

The bound manager routes each repeat marked `high` by where the wish already stands, and decides that day on each repeat marked `low`:
- the earlier texts are only rows or past messages, so a rule is missing: route it as a Monday pattern;
- an earlier text is a rule or a memory entry, so the wish already has an owner: revise or merge the owning rule in place so it stays clear and minimal, place deterministic enforcement in code where a deterministic check covers the fault class, and list every other place still stating the old rule with its edit or notice.

## Rules that contradict the user

The daily run alone compares the user's own words in its window with the standing rule files as `origin/main` holds them: `prompts/master.md`, `prompts/task_base.md`, `prompts/task_manager.md`, `prompts/manager_workflows.md`, `prompts/web_reply.md`, `prompts/thread_reply_format.md`, and the `SKILL.md` of skill plan-approval and of skill file-server. When the config sets no `backends.calls.judge`, the run makes no comparison and its report leaves the comparison out.

One `charliebot backend run --call judge --one-shot <system-file> --task-file <task-file>` call makes the comparison. Its task file holds each rule file whole with its path, then each candidate except the plan notes as a message: an id from its `session_id` and `event_id`, its `timestamp`, the end of its `previous_web_reply` and its `text`. Its system prompt is:

> You compare what a user wrote to his agents in one day with the standing rule text that those agents read. You report contradictions exactly, with verbatim quotes, and you report nothing when there is none.

Its task file ends with this request:

> Find each place where a rule sentence, followed as written, makes an agent do what the user in one of these messages refuses, or keeps it from doing what the user asks for as a standing way of working.
> - A message that corrects one piece of work, asks for new work or reports a program error counts only when a rule sentence is what led the agent there.
> - A rule that already says what the user wants does not count, even when an agent broke it.
> - Leave out a pair when the user's words fit the rule's own exception.
> Answer in JSON only: {"found": [{"message": "<id>", "user_words": "<verbatim>", "file": "<path>", "rule_sentence": "<verbatim>", "why": "<one sentence>", "sure": "high" or "low"}]}

The run keeps a hit when both quotes are verbatim, `origin/main` still holds the sentence, and no later message of the user takes the words back. It reports each kept hit with the user's words, their `session_id` and `event_id`, the file, the sentence and the edit that would end the contradiction, and names the running fix when one covers it. The report also states the number of hits, or the error when the call fails.

The bound manager routes each hit that day as it routes a Monday pattern: it lands a reversible edit through `--task-type implement`, and it presents a gated one to the user.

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
