---
name: file-server
description: Must invoke when presenting a file to the user. The CharlieBot server has a built-in file browser that serves any file on the host filesystem.
version: 1.1.0
---

# File Server

Share files and directories with the user by generating links to the CharlieBot file server. The server serves any file on
the host filesystem.

## URL Format

```
<base_url>/absolute_filepath/<absolute-path>
```

`<base_url>` is the CharlieBot URL resolved from HOST MEMORY (the **CharlieBot URL** entry). The path after
`/absolute_filepath/` is the absolute filesystem path with its leading `/` removed. This is the sole canonical prefix: the
legacy `/files` and `/file` spellings are unmounted and answer 404, so never write or repair a link onto them. The file
server sits behind the access key, so an unauthenticated browser navigation gets the unlock form, not the file.

A file path returns the file for download, with its MIME type detected. A directory path returns an HTML listing with
clickable entries.

## Publish Lane

Links that reach readers beyond the operator come from `charliebot publish <artifact-path>`. The command prints the
published URL. Each publish gets a fresh 22-character random token, so a link cannot be guessed from the page name, and
publishing the same file twice overwrites nothing. Publishing refuses unless the publish directory has an `index.html`,
because without one the host's static server would list every link.

A host can publish through an external program instead: `publish.command` holds its argv. The program prints the reader URL
as its one line of stdout and exits 0. When it exits non-zero, `charliebot publish` exits 1 and shows its stderr. The host
skill that installs the program documents its lane options. A host configures one lane: `publish.command`, or the pair
`publish.dir` and `publish.public_base_url`.

Share external reader links only through `charliebot publish`. Slack, Discord, and Feishu replies that carry a file-server
URL are refused with HTTP 422, which names the URL and the publish command. The one exception, a Slack conversation whose
only members are the operator and the bot, is set out in the Delivery section of the reply-format instructions. Those URLs
remain for operator review and chat embeds.

## When to Use

Whenever you present a file to the user (logs, traces, checkpoints, images, configs, and so on), generate its URL instead of
dumping its contents into chat. This matters most for large files (traces, logs, pickles), binary files (images, model
checkpoints), and directories the user may want to browse.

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
6. A delegated spec that changes the CharlieBot Web UI's appearance follows the Web UI Screenshots section of
   `prompts/task_base.md`.

## HTML Artifacts

Generated HTML artifacts (reports, plans, dashboards) must satisfy:

- A full document with doctype, html, and body tags.
- Self-contained: inline CSS and JS. External resources come only from `cdn.jsdelivr.net` or `unpkg.com`.
- Self-explanatory: a reader with no prior conversation or project background understands the page on the first read. The
  page's language follows the user's artifact-language preference; the templates stay English.
- Every statement sentence carries one label, in the page's language: a fact is its own source link
  (`<a class="lb fact" href="...">Fact · source</a>`) or carries a local-source marker
  (`<span class="lb fact dl-local">Fact · path or command</span>`); an inference reads `Inference · basis: ...`; a guess
  reads `Guess · what would decide it`; an unchecked statement reads `Not checked`. A Chinese page writes 事实 · 来源,
  推断 · 依据：..., 猜测 · ... and 没有核对. The page header's result sentences carry labels; its headline, kicker and
  meta chips are titles. A table takes one shared source label under it, or one label at the end of each row; a figure's
  label sits in its caption. A block that states no claim, such as the requester's restatement or a planned step, carries
  `data-nolabel`. `charliebot artifact check` fails a statement without a label, a fact label without a source, an
  inference without a basis, or a guess without its deciding text.
- Sandboxing: chat embeds render through srcdoc with a sandbox attribute, which denies access to the parent window, cookies,
  and storage. The plan panel viewer runs same-origin without a sandbox, because its in-frame comment tray needs
  same-origin; plan artifact content is trusted master-authored output.
- Visually polished, and denser than markdown. Several artifacts per response are supported.

### Explain Follow-Ups

A request for more explanation of a page writes a new explain page named by its own topic slug, which links to the page
it expands. The expanded page stays unchanged, except that a factual error or a superseded claim on it is corrected in
place. Version numbers are reserved for legs compared side by side.

### Page Opening, Height and Folding

- Answer at the length of the question. A request to understand something gets its explain page
  (Artifact Genres in `prompts/manager_workflows.md`), and the chat reply stays short, with the depth on the page. The
  session status stays outside the answer's length.
- On a debug, explain, or understanding page, open `main` with the requester's words: one `blockquote.asked` that holds
  their words verbatim, a `data-kind` that names the kind of event holding them (`user`, `agent`, `scheduled`, or
  `thread`), and a link to that session. Follow it with one plain restatement of the request. Keep this opening outside
  every fold, with no other block before it. `charliebot artifact check` fails a page whose quote is not the first
  content of `main`, sits inside a fold, or whose words do not appear verbatim (whitespace aside) in the named session's
  events of that kind.
- For debug, explain, plan, understanding, sitrep, and waiting pages, aim for an open-part height of 2000 px or less at
  the 1280 px probe width. The 2000 px height is a soft target: a page over it passes the check with `ok`, and no height
  blocks page sharing, plan registration, or `web status set`. Keep the requester's opening words and their restatement
  (on a debug, explain, or understanding page), the conclusion, one drawn figure that shows the change, one worked
  example the reader can check by hand, and every choice with its options, demos, recommendation, and tradeoff open.
  On an explain page, the GRAMMAR comment of `prompts/explain_template.html` sets the figures and examples instead.
- A delegated page spec states the 2000 px height as a soft target, never as a hard gate.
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

Pages of every genre pass the cold-read gate: `plan`, `understanding`, `sitrep`, `debug`, `explain`, and `waiting` (a waiting
page is the `prompts/web_reply.md` Form page). The gate has two parts: the genre's mechanical assertions, and one cold read
of the final page. The PII scan keeps paths in workspace form and names people by role.

- A page reaches the user only after its genre's assertions pass: page sharing, plan registration and the status set run them
  (the status set also runs the fork assertions); where the assertion names a line, a failed assertion is reported with that
  line, and the page is revised and checked again.
- The final page passes the cold-read gate once: after its assertions pass, on bytes that no later change touches, with
  `--trigger` set to the chat message that started the page. The cold read of `charliebot web status set` reads the item
  with its page and counts as that page's cold read, so start no second cold read for it. Each Waiting on you item takes
  one cold read.
- The cold read is one model pass without context. It reads only the page and answers the eight questions in
  `prompts/cold_read.md`. Its trigger is the chat message that started the page. For a plan, use the understanding page's
  goal sentence verbatim; without an understanding page, use the originating request.
- Run a plan version's cold read after the Improve round, in the same turn as verify. For every other genre, including
  understanding, start the cold read before sharing, in the same turn as its Source Check when that check applies, and
  fold the findings of both into one revision. A later `charliebot plan amend` that changes a plan version's bytes starts
  that version's gate again (its assertions, then one cold read), unless the amend only answers cold-read findings.
- A manager's cold read runs in a child session; after the child returns, end the turn, and its report wakes the manager.
  A worker's cold read runs in the foreground and prints its report. The report names the page path, the SHA-256 of the page
  bytes read, each failed model attempt, the answering model, and the eight answers verbatim.
- Page height follows Page Opening, Height and Folding above.
- Revise the page in place when a cold-read signal appears:
  - answers 1, 2, or 3 differ from intent; answer 2 also signals when its epistemic state conflicts with the page labels;
  - answer 4 names a section other than the first content section, or answer 6 answers no to any part of the trigger;
  - answer 7 lists a term, or answer 8 says `NOT STATED` for any part of a page that reports a run;
  - on a plan or understanding page, answer 3 omits a decision that the reader is asked for;
  - answer 3 contains `FOLDED`, `NO DEMO` or `SETTLED` for an open decision, or omits an option shown on a visible
    option line; a choice that the page settled is named in the settled block or in Other Details;
  - answer 5 names a re-read point that is a `div.fork` decision fork in section 1, a jump between a fork and another section,
    a run, its variables, or a difference between compared legs.
  Revise each genuine clarity gap, and skip false positives on established project or domain terms; a shorthand that answer 7 lists is a genuine gap. For a plan, register the revision with `charliebot plan amend`. When
  verify runs, combine the cold-read revisions and the verify findings in one amend. A revision that answers cold-read
  findings closes with `--assertions-only` and starts no second cold read, unless answer 7 listed a term.
- Answer 5 is `none`, or a list whose points begin with `-`; a heading line that opens the list is not a point. Answer 5
  lists only the points the reader could not follow without going back. Until a calibrated threshold separates readable
  pages from unreadable ones, the count of its points is advisory: the check prints the count with its points, exits 0
  for any count, and no count fails the page or starts another cold read. Each point is read as a signal under the rules
  above.
- A reader-format fault is not a page failure. The gate cannot read an answer whose question 5 is neither `none` nor a list,
  whose `none` sits beside a list, or that the parser refuses: a question with no reading, or a `none` beside a finding of
  the same question. The foreground check reads again, up to three reads in all,
  then exits with an error that starts `cold-read reader fault`: the page got no verdict, so run the check again. A child's
  cold read takes its next backend, and its report names each fault as a failed attempt.
- Register or share a page only after its cold read shows an answer: the report's `backend` line and its `re-read points`
  line. A report of every model failed is no answer.
- When a cold read fails, say so in the reply. When the page changes after the read starts, check every answer against the
  current page.

### Source Check

The Source Check covers every factual claim the user may rely on: a cause, a mechanism, a derived number (a sum, ratio, or
difference the page computes), and a current system value, count, time, or status. It also checks the proposal premises in
`source_check_spec.md` for every option and acceptance criterion. The cold read judges readability; the source check judges
the facts.

- A plan page takes the verify round of the plan-approval skill in place of this check.
- An understanding page, or a page with an open fork or a proposed option or acceptance criterion, is shared only after a
  separate read-only fact-check worker checks it and the author folds the findings in. Correct each claim, or give its
  sentence the `没有核对` (`Not checked`) label. When a premise fails, drop or rewrite the option or criterion, and
  check the rewritten premises before sharing.
- Any other page starts its check in the same turn as its cold read, before sharing. The author corrects the page in
  place with the findings of both.
- `source_check_spec.md` in this skill's directory is the task spec for the fact-check worker.

### Taste Check

Every page with an open decision (a `div.fork` without `p.resolved` or class `resolved`) or a line in its settled block
(`details#settled`) passes a read-only taste-match check before it reaches the user.

- `taste_check_spec.md` in this skill's directory defines the worker contract (`Scope: taste-match`) for every page genre.
- A page with an open decision or a settled line reaches the user after its taste-match check has run; on a
  non-assertions-only check, the page checker dispatches that check with the cold read.
  A waiting page's check dispatches the taste-match worker alone, because its cold read runs at `web status set`. A page
  whose cold read runs separately dispatches the same contract through read-only verify delegation before delivery.
- A taste-match check lists only the open decisions and settled lines that have no usable verdict in the page's lineage,
  or whose verdict the page has changed since and still holds back. A pure merge revision that adds no open decision
  lists none of its items unless a verdict it holds still holds back the edited page. An open decision that the check does
  not list keeps its lineage verdict, and the parser does not judge a verdict line that names no listed item.
- The harness enforces two deterministic contracts. Page assertions verify every cited choice-precedent identifier against
  the taste store (`taste-cited`). The pre-delivery gate checks pages only. It refuses a page, a status update, or a publish
  of a page, whose open decisions or settled lines lack a completed taste-match verdict, whose reported omission or settled
  precedent is unaddressed, or whose settled line the check did not judge `settled-by-taste`. Chat replies and reports are not
  checked by the gate; the rule text in `prompts/master.md` governs them.
