---
name: file-server
description: Must invoke when writing or sharing an HTML page, or giving the user a file. The CharlieBot server has a built-in file browser that serves any file on the host filesystem.
version: 1.1.0
---

# File Server

Share files and directories with the user by generating links to the CharlieBot file server.

## URL Format

```
<base_url>/absolute_filepath/<absolute-path>
```

`<base_url>` is the CharlieBot URL resolved from HOST MEMORY (the **CharlieBot URL** entry). The path after
`/absolute_filepath/` is the absolute filesystem path with its leading `/` removed. This is the sole canonical prefix: the
legacy `/files` and `/file` spellings are unmounted and answer 404, so never write or repair a link onto them. The file
server sits behind the access key, so an unauthenticated browser navigation gets the unlock form, not the file.

## Publish Lane

Links that reach readers beyond the operator come from `charliebot publish <artifact-path>`, which prints the published
URL. Each publish gets a fresh 22-character random token, so a link cannot be guessed from the page name, and publishing
the same file twice overwrites nothing. Publishing refuses unless the publish directory has an `index.html`, because
without one the host's static server would list every link.

A host can publish through an external program instead: `publish.command` holds its argv. The program prints the reader URL
as its one line of stdout and exits 0. When it exits non-zero, `charliebot publish` exits 1 and shows its stderr. A host
configures one lane: `publish.command`, or the pair `publish.dir` and `publish.public_base_url`; the host skill that
installs the program documents its lane options.

Where the host's publish skill documents audience options, give them after `--` to name who can open the page, and make a
page that serves the operator alone private.

Share external reader links only through `charliebot publish`. Slack, Discord, and Feishu replies that carry a file-server
URL are refused with HTTP 422, which names the URL and the publish command. The one exception, a Slack conversation whose
only members are the operator and the bot, is set out in the Delivery section of the reply-format instructions. Those URLs
remain for operator review and chat embeds.

## When to Use

Whenever you present a file to the user, generate its URL instead of dumping its contents into chat.

## Rules

1. Share a generated file link only after `charliebot files probe` confirms HTTP 200 for that exact URL.
2. Present the link in markdown format: `[descriptive text](url)`.
3. **If the file is a Perfetto/Chrome trace** (a `.json` trace from training or profiling, or a directory of rank traces),
   always include a Perfetto viewer link alongside the file link. Read the `perfetto` skill for the viewer URL. A file
   counts as a trace when its name matches `trace_rank*.json` or `*trace*.json`, when it lives under a `trace/` or
   `profile/` directory, or when the user called it a trace, profile, or perf capture.
4. Write a raw filesystem path as plain text, as `path:line`. The CharlieBot UI renders a markdown link around a raw local
   path as a dead link. Wrap only a file-server URL in `[descriptive text](url)`.
5. An artifact shared beyond the operator (a Slack post, a group report) ships comment-disabled. The comment tray belongs
   to the operator's own review flow.
6. A delegated spec that changes the CharlieBot Web UI's appearance follows the Web UI Changes section of
   `AGENTS.md`.

## HTML Artifacts

Generated HTML artifacts (reports, plans, dashboards) must satisfy:

- A full document with doctype, html, and body tags.
- Self-contained: inline CSS and JS. External resources come only from `cdn.jsdelivr.net` or `unpkg.com`.
- Paths stay in workspace form and people are named by role.
- Self-explanatory: a reader with no background understands the page on the first read. The page's
  language follows the user's artifact-language preference; the templates stay English.
- Every statement sentence carries one label, in the page's language: a fact is its own source link
  (`<a class="lb fact" href="...">Fact · source</a>`) or carries a local-source marker
  (`<span class="lb fact dl-local">Fact · path or command</span>`); an inference reads `Inference · basis: ...`; a guess
  reads `Guess · what would decide it`; an unchecked statement reads `Not checked`. A Chinese page writes 事实 · 来源,
  推断 · 依据：..., 猜测 · ... and 没有核对. The page header's result sentences carry labels; its headline, kicker and
  meta chips are titles. A table takes one shared source label under it, or one label at the end of each row; a figure's
  label sits in its caption. A block that states no claim, such as the requester's restatement or a planned step, carries
  `data-nolabel`. `charliebot artifact check` enforces the labels.
- A fact label's link to an HTML page opens at the sentence the fact rests on: it ends in `#:~:text=<exact words>`,
  percent-encoded (`-` as `%2D`). The words occur once on the page and sit in one paragraph or table cell, wholly to
  one side of any code span. On a GitHub file page the section's anchor goes first: `#<section>:~:text=<words>`. A
  source whose sentence you could not read keeps its plain link.
- A figure of a distribution, or of one value compared between groups, comes from `charliebot artifact chart` on the
  rows that the page counts. Each split that the rows carry and the reader can ask for is a `--by`. `--population`
  states which data is counted and what it leaves out. Data taken under different conditions goes in separate figures.
- Scripts: a page's own scripts run only in the isolated view (`?scripts=isolated`, no login and no comments). The
  default view runs the server's scripts and the explain template's math scripts, so a page works without its own.
  A copy button is `<button data-cb-copy="ID">`, which copies the element with that id as rich and plain text.
- Sandboxing: chat embeds render sandboxed through srcdoc; the plan panel viewer runs same-origin for its in-frame
  comment tray.

### Explain Follow-Ups

A question about one passage of a page is answered directly in the reply. A new explain page, named by its own topic
slug and linked to the page it expands, is written only when the user asks for a page or the explanation needs one (a
figure, a worked example, or more than a reply holds). The expanded page stays unchanged, except that a factual error
or a superseded claim on it is corrected in place. Version numbers are reserved for legs compared side by side.

### Result Pages

A page that reports or explains a model, a kernel, or a training or inference run answers the reader's next questions in
its first version. Before sharing, check the page against this list and add what it leaves open, at most five additions,
the most useful first:

- structure: a drawing of the parts with each layer's input and output shape, what changed, and which precision runs where;
- the time or memory of each part;
- for measured results: a chart of the data, also on the page as an image (`<img>`) that the reader can copy or save into
  a team document; where HTML Artifacts names `artifact chart`, the image shows that figure;
- for any speedup, inference and pipeline work included: which part and steps were optimized (such as the kernel, or the
  pipeline before or after it) and how each change makes it faster; for a kernel or a training-speed optimization, also
  what headroom is left, and for a kernel, where it sits on the roofline model;
- a side-by-side comparison with the baseline or the other option under the same conditions;
- the reason for each surprising number or choice: slower than expected, at odds with an earlier page or an outside
  figure, or a part left unchanged;
- how it was measured: the run, the data, the controlled variables, and where the raw data or trace is;
- the result under another condition: a larger model or batch, a longer context, another precision or other hardware.

Where the data does not exist, one line on the page says so. An addition that the conclusion does not need goes in a fold.

### Show It Working

The reader stops at a result, a rule or a question about something that the page has not yet shown working.

- Set the scene first: the conclusion and what is asked of the reader, what the thing is for and who uses it, and the
  problem that set this off, with why it matters.
- Follow one real case with named actors and values, small enough to check by hand: "jobs 4 and 7 both ask for
  the last free GPU". Say who does what, in order, before the first result, rule or question that rests on it.
- Carry that case to the end: how it runs now, how it runs after the change and where it fails. Each question, also one
  added later, shows what it is about and what each option does to a case.
- Beside each point, give the facts the reader needs to judge it, such as what a test covered, and say each thing
  once. The rest folds or stays out.
- Say each name and each measure, where it first appears, by what it does in the case: who is cut off by which limit,
  what is compared with what and which way is good. Where the plain description serves, use it alone.
- Give each step its reason beside it, from what the reader wants or has said. State a risk with its remedy.
- One paragraph, table or figure carries one point; a change of structure is drawn as now beside after.

### Page Opening, Height and Folding

- Answer at the length of the question. A request to understand something gets its explain page
  (Artifact Genres in `prompts/manager_workflows.md`), and the chat reply stays short, with the depth on the page,
  unless "Explain Follow-Ups" answers it in the reply.
- On a debug, explain, or understanding page, open `main` with the requester's words: one `blockquote.asked` that holds
  their words verbatim, a `data-kind` that names the kind of event holding them (`user`, `agent`, `scheduled`, or
  `thread`), and a link to that session. Follow it with one plain restatement of the request. Keep this opening outside
  every fold, with no other block before it. `charliebot artifact check` fails a page whose quote is not the first
  content of `main`, sits inside a fold, or whose words do not appear verbatim (whitespace aside) in the named session's
  events of that kind.
- For debug, explain, plan, understanding, sitrep, and waiting pages, aim for an open-part height of 2000 px or less at
  the 1280 px probe width — a soft target: a page over it passes the check with `ok`, and no height blocks page sharing,
  plan registration, or `web status set`; a delegated page spec states it as a soft target, never a hard gate. Keep the
  requester's opening words and their restatement (on a debug, explain, or understanding page), the conclusion, one
  drawn figure that shows the change, one worked example the reader can check by hand, and every choice with its
  options, demos, recommendation, and tradeoff open. On an explain page, the GRAMMAR comment of
  `prompts/explain_template.html` sets the figures and examples instead. A result page, explain pages included, also
  takes the figures of "Result Pages". On a debug, explain, understanding, or fix-selection page about a problem, the
  conclusion says first, in plain words, whether an existing mechanism is broken, with what that does to the user, or a
  capability is missing. A broken mechanism stays outside every fold.
- A page that asks the user to decide, where any option leads to something working differently (a merge, a design, a
  setting, a method later work will follow, a rule text), recommended or not, default or not, even after a later plan
  or approval, shows open, before the options, how it works now, how it works after, why that gives the result, and
  one example followed through both; one explanation may serve several choices. Where no option puts a change into use
  (a login, a credential or access grant, a purchase, a message to send, a budget and the ways to stay within it, a
  test run, a fact only the user has, closing or continuing work with no named change), the page needs none of this.
- Use folding alone for an overage, and keep all page text and the template style verbatim. When a draft is over 2000 px,
  fold its secondary material; the three tallest open blocks that `charliebot artifact check` names are the first
  candidates. When only the required content stays open, stop folding, even above 2000 px. `charliebot artifact check`
  reports the measured height, the overage, and those blocks.
- Return a revision together with the intent of each change. On a debug, explain, or understanding page, put that intent
  in one folded block after the last section, and keep the page body to the current state. A plan keeps its revision
  intent in `charliebot plan amend --note`.
- When the user reports that a page is unreadable, disorganized, or structurally wrong, rebuild the page from scratch on
  a clean structure.

### Cold-Read Gate

Every page (`plan`, `understanding`, `sitrep`, `debug`, `explain`, `waiting`) reaches the user after its genre's
assertions pass and one cold read of the final bytes has answered. `charliebot artifact check` runs both; page
sharing, plan registration and `web status set` enforce the assertions. Every path that sends a page, `artifact wrap`
included, runs `tag-structure` (each tag pairs up) and `page-layout` (at 1920 and 411 px no block leaves the page's
column and the page does not scroll sideways). A web reply, `web status set`, a thread
reply and `publish` also hold a session's genre page, other than a waiting page, until that session records
a cold read of it, or two cold-read children of it have ended with no answer in the delivering session. The cold read
answers the eight questions of `prompts/cold_read.md`.

- `--trigger` is the chat message that started the page; for a plan, the understanding page's goal sentence verbatim,
  or the originating request when there is no understanding page. A check that runs the cold read requires it.
- Start the cold read in the same turn as the Source Check or verify, and fold all findings into one revision. A
  waiting page's cold read runs at `web status set`, one per Waiting on you item; start no second read for it.
- Revise the page in place for each real gap: an answer that differs from your intent or the page's labels, a problem
  that becomes clear only after the first content section, a trigger part left unanswered, a listed term,
  `NOT STATED`, or `FOLDED`, `NO DEMO` or `SETTLED` on an open decision. Skip false positives on established project or
  domain terms; a shorthand that the term question lists is a genuine gap. Re-read points are advisory signals under
  the same rule.
- A revision that answers cold-read findings closes with `--assertions-only` and starts no second cold read, unless
  the term question listed a term. A later `charliebot plan amend` that changes a version's bytes starts that
  version's gate again, unless the amend only answers cold-read findings. When the page changed after the read
  started, check every answer against the current page.
- `cold-read reader fault` or a report of every model failed is no verdict: run the check again, and say so in the
  reply when it still fails.

### Source Check

The Source Check judges what the user acts on first (the main conclusion, the headline numbers, the decisions and next
steps), then the other facts; the cold read judges readability. A plan page takes the verify round of the plan-approval
skill in place of this check. The fact-check worker is a `--task-type verify` delegation without `--backend`: the
`verify` call class of the host names the model that was tested for this check. It reads
`$CHARLIEBOT_REPO_ROOT/prompts/source_check.md` itself and finds the evidence itself: its task spec holds only the
page, the hand-over message, the session that made the page and each source file that another rule requires (such as
the form of a signed text), and its other sections point to that file.

- On a sitrep, debug or explain page, the check is two runs of one task spec at the same time, each with its own
  `--request-id`: one run alone misses about half of the errors in what the user acts on. The author folds the findings
  of both, with those of the cold read, into one revision.
- An understanding page, or a page with an open fork or a proposed option or acceptance criterion, is shared only after a
  separate read-only fact-check worker checks it and the author folds the findings in. Correct each claim, or give its
  sentence the `没有核对` (`Not checked`) label. When a premise fails, drop or rewrite the option or criterion, and
  check the rewritten premises before sharing.
- Any other page starts its check in the same turn as its cold read, before sharing. The author corrects the page in
  place with the findings of the check and the cold read.
- A later change to the conclusion, a headline number or a decision that does not come from these findings starts the
  check again.
- One header meta chip of the checked page names the model that checked it and the number of claims corrected.

### Taste Check

A page with an open decision or a settled line reaches the user after its taste-match check has run;
`prompts/taste_check.md` is the worker contract. On a check that is not assertions-only, a manager's
`artifact check` dispatches the taste-match check with the cold read — alone on a waiting page, whose cold read runs at
`web status set`; a page whose cold read runs separately gets the same contract through a read-only verify delegation
before delivery.

- The gate refuses a page, a status update, or a publish whose open decisions or settled lines lack a completed
  verdict or leave a reported omission, settled precedent or settled line unaddressed; its message names the item.
  Chat replies and reports are not gated; the rule text in `prompts/master.md` governs them.
