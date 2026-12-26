---
name: plan-approval
description: Sets who approves CharlieBot work and how, with the approver the body names. Use when starting or offering repository work, writing an understanding page or a plan, or preparing to delegate implementation, and on plan feedback, an approval, a take off, an e2e handover, or closing a plan or its session.
user-invocable: false
---

## Scope

- This skill governs a line's plan approval, which covers the settled plan terms. The runtime gate judges each
  `/delegate` or `/improve` request separately.
- A delegated worker, reviewer, or improve-loop worker follows its task contract and presents no plan of its own; it
  still stops and reports a blocker, contract conflict, or required scope expansion.

## The principle

Action Boundaries in `prompts/master.md` and the host's resident memory entries in `$CHARLIEBOT_HOME/memory` set the
approval boundary of each step.
Each line approves its own plan after verify. Its approver, named in its body, answers each understanding page that
waits before work builds on it, and judges a product that affects other people or cannot be undone.
The approver is the user, or the parent node for a child whose reading the user has reviewed or that an e2e handover
covers (`prompts/master.md`, `prompts/task_manager.md`).

**approval object = sections 1 and 3 + 4.1 Schema + resolved Trade-offs + entries
promoted from Other Details.** Plan approval covers these exact terms. The `BLOCK KIT` comment
in `prompts/plan_template.html` is the canonical grammar for the plan surface.

## Understanding

An understanding page lists the divergences of a request that admits several readings; the trigger is Intent First in
`prompts/master.md` (improve rounds follow their direction file). The page exists whenever the trigger holds, whatever
the work's size.

Before settling the design, walk through the result from start to finish as the operator and as each person who
sees or uses what the work produces. Address each difficulty in the design or put it to the approver.

The judgment, conclusions and text of an understanding page or a plan are the line lead's own, never a worker's:
large-material reading goes to read-only workers, which return their conclusions in small material for
the lead to write the page from.

- The page is `artifacts/understanding_<slug>_v<n>.html`, on the style of `prompts/plan_template.html`; the file-server
  skill sets its opening and folding. Its `main` holds the goal with its why, the deliverable through one worked
  example and one figure, acceptance criteria (each a trigger and an observable result), non-goals, and the
  divergences as `div.fork` blocks. A request that changes a CharlieBot web page shows a demo of the changed page
  beside today's at each size `charliebot land --help` lists, with real content.
- One open `p.tracking-issue` names the existing issue to reuse or the place for a new one, or states that host rules
  require none. When they need one, the approver's answer on it chooses the issue and releases the tracker writes and
  the build, whatever the reading threshold; its identifier rides as a header meta chip on the page and the plan.
- Don't guess: show every unstated point where different readings lead to different designs on the page as a
  numbered divergence, and never silently pick a reading. When an active row settles a point under Action Boundaries in
  `prompts/master.md`, write that point as one line of the page's settled block (`details#settled`,
  `prompts/plan_template.html`); write each other point as a numbered divergence.
- Map each outcome that the request names to a deliverable or a divergence, and state the share of the problem the
  deliverable covers. The page holds no implementation mechanisms or technology choices; when the fix follows from
  why something happened, settle the root cause first and state its evidence, each claim with its anchor, in one block
  between goal and deliverable.
- Each option and acceptance criterion rests on a read of the code, config and earlier user decisions behind it, and
  passes the proposal premises of `prompts/source_check.md`.
- An answer on a divergence, in any wording, releases the line on the answered reading; an unmentioned divergence keeps
  its recommendation. A departure from the user's stated method follows the Design section of
  `prompts/manager_workflows.md`.
- When a pick entry's answer starts with `This should not be a question`, settle its question on the
  recommendation that the entry carries. Judge whether that action takes a high-consequence step
  (Action Boundaries in `prompts/master.md`) from the question and the Waiting on you item you wrote;
  when it does and the entry does not name that step, keep the question in Waiting on you and ask for
  the take off of that step.
- When that recommendation keeps the user in the loop, choose the reversible option you judge right that does
  not wait for the user, and name the choice, in the reader's everyday words; when the right
  action takes a high-consequence step, keep the question in Waiting on you and ask for the take off that names that step.
- When a reply that is not a pick says that a question should not be asked, settle only the Waiting on
  you item or page question that the reply quotes or names, or the sole open item, on that question's
  recommendation under the same high-consequence condition. When several items are open and the reply
  names none, ask the user which item the reply means.
- Apart from the tracking-issue answer, an understanding page waits for its approver only when the estimated work
  exceeds about one worker-day (8 hours of worker time) or its result reaches other people (the reading threshold),
  on root and child lines alike. A page whose approver is the user waits only while no e2e handover covers its reading
  (`prompts/master.md`). A waiting page is a Waiting on you item for a user approver; for a parent approver it goes to
  the parent node, which answers from the reading the user approved for its own line. While the page waits, continue
  read-only research for the plan.
- Below the reading threshold the page is short and does not wait for its approver (the tracking-issue answer
  excepted). It is written before dispatch with no independent reader round before dispatch; the page is shared after
  dispatch, once the checks of skill file-server pass. The line proceeds on the recommended reading, and
  its delivery names the reading taken at each divergence.
- The plan registry, the verify round, and plan approval start with the plan that follows the page. The plan carries
  the understanding page's file path as a header meta chip; section 1 states the goal in its own words and explains
  each term the user did not write where it first appears.

## Plan

- The plan is written under the authorship rule of the Understanding section, from a read of the codebase, as a
  decision surface on the template block kit: numbered Trade-offs for the questions that Action Boundaries in
  `prompts/master.md` asks the user about, and each other reversible design choice as an Other Details entry with its
  reason.
- Contract text (rule sentences the plan lands verbatim in prompt docs, skills, or task specs) is in the
  standing-reality form before presentation and passes the three prompt-admission checks in
  skill writing-style, genre model-text. A plan whose task specs guide worker implementation checks its design
  against the Coding Principles in `prompts/task_base.md`.
- Render it per the USAGE note atop the BLOCK KIT comment in `prompts/plan_template.html`, register it with
  `charliebot plan present` (verbs per `charliebot plan --help`), and run the Cold-Read Gate of the file-server skill
  with `--genre plan`. The plan registry is the live truth; record the code baseline when the plan pins one.
- An improve-loop plan's approval object covers repo, goal, iterations, work branch, and merge-back.
- Keep the decision, necessary scope, and acceptance visible; put operational history in `$CHARLIEBOT_HOME/LESSONS.md`
  and supporting detail behind links or folds. A chat reply about a plan is at most five bullets with the page link.

## Feedback

- Replies that touch the plan (Trade-off resolutions by number, added constraints, questions, changed terms) are
  feedback, not approval. Fold each in and register the revision with
  `charliebot plan amend --note <why this version differs>`. The body stays the complete current design with no
  revision marks; `charliebot plan diff` gives the differences.
- A style finding on one passage stands for its pattern across the whole artifact.
- When the user names a text change for review, a change touches the user's schema, or the delivery of an option lands
  rule text that decides what requires approval, show the original text beside its diff, with every command written
  out in full.
- Only a user reply changes the goal. Section 1 of each version keeps the words of its lineage's most recent
  registered version (`plan amend` refuses other words). A user reply that changes section 1 starts a new lineage,
  whose source names the replaced lineage's first version. A lineage keeps its first version's form: later versions
  retain `p.non-goals` when the first version has it, and add none when it does not.
- An Other Details entry the user asks to control joins the approval object. At approval, each unmentioned Trade-off
  that the approval covers takes its recommendation; decisions that only the user makes stay with the user.

## Approval

- Carry a line's work to delivery on its reading, and pause at high-consequence steps that wait for a take off.
  The reading is the answered understanding page, or the recommended reading when that page does not wait.
- A user message in a running line is feedback.
- A request to stop, in any wording or language, or a cancel stops the line.
- The line's approval covers the plan terms other than decisions that only the user makes.
- A plan revision or fix round that changes a look is approved by the parent with a new demo, judged against the demo on
  the understanding page and the user's words that the change answers; the user's notice shows both demos, and waits for nothing. A fix round that answers a complaint about a look quotes the user's words.
- Each other decision that only the user makes waits for the user's answer in the child's session.
- Before each high-consequence step, hold a take off that names the step; Action Boundaries in `prompts/master.md` sets
  when to ask for the night's steps. On a page, the text of each option whose delivery includes such a step names that step.
- A pre take off names lines and steps ahead of time. It holds until those lines deliver.
- Before a take off, state the goal, blast radius, and undo plan.
- For a deletion, list each path and its size. Send each rule or code change that other nodes follow to their managers.
- Recheck every cited number and attach its result so the user can approve a step that already works.
- Give the user a diagram or worked example and list the alternatives with their consequences in one read.
- Under a Linear ticket, post one comment per plan lineage or direct change, following the Write language rule in
  skill linear. The comment states the landed design, the resolved choices and the commit. Work without a
  ticket posts nothing, and the plan stage never creates a ticket. The write follows the master prompt's External
  System Writes rule.

## E2E Handover

The master prompt (E2E Handover) holds the approval boundary. This section holds its procedure.

- The full operator turn that receives an e2e handover creates a manager child for any work that needs turns after the
  current one. That turn may run in any session, including one tied to a thread with other people's messages. The child
  listens to no thread other than its own direct-message thread with the operator, so its later rounds need no operator
  message, and it takes its direction from the operator's words and the handover alone.
- Each manager carries the source user message and the handed-over goal in its Goal. Each child carries the same handover and
  source in its first message and its Goal.
- Each manager's first reply states, in the reader's everyday words and not a fixed phrase: the goal, the expected
  high-consequence steps, the actions that still need the user's own action, the send boundary, and how the user withdraws
  the handover.
- A session that received the handover applies the read-only turn rule of `prompts/thread_reply_format.md` (Full and read-only
  turns) on each turn whose input carries another person's message.
- A manager that receives a withdrawal passes it to its parent while the parent carries the handover, and to each child that
  carries it. Each child's Goal drops the handover. The reply to the withdrawal states, in the reader's everyday words, each
  high-consequence step the agent chose to take under the handover, and how to undo it.

## Verify

- A plan reaches the user after it passes its mechanical assertions, is registered, completes one Improve round, folds
  the findings of verify and cold read (plus the Taste Check of the file-server skill when it holds an open decision),
  all started in the same turn, and then receives plan approval.
- The Improve round runs once per lineage, on its first registered version: the line's manager answers the page's
  Improve request (`web/static/js/reply_shortcuts.js`, kind `improve`) itself. Section 1 and the resolved choices stay
  fixed; doubts about them become questions for the approver. It ends with an amended version that adopts a better
  design, or the manager's statement that none beats the current one.
- Verify is a read-only repo-less delegation on a registered plan; `prompts/verify.md` holds its checks. Its spec's
  Goal quotes the registered version's section 1 by path. Source Files name the lineage's first version, the
  understanding page when one exists, and the replaced lineage's first version when there is one. Requester Words names
  the originating request and each session whose later user replies extend the yardstick, by session id and user-event
  kind; the manager chooses these sessions, and the worker reads every user reply in them, and only there.
- The verify spec also checks each wait, test and user question against the requirement it protects
  (`prompts/manager_workflows.md`, Design section), each rule change against the three prompt-admission checks in
  skill writing-style, genre model-text, and each requirement the user stated for this work against a check in the
  plan that fails when the requirement is not met, placed before any tuning toward a number. A step that names no
  requirement, a user-stated requirement without such a check, or a rule change that fails a check, is a finding; the
  line answers a finding on a wait or question by settling the choice and naming it.
- The initial plan is revision one; versions between triggers share a revision. User feedback or a design change outside
  a findings fold starts a new revision; verify and cold-read folds stay in the current one.
- Verify round 1 runs on each revision: full for a lineage's first revision and when the structure changes, else full or
  a declared delta whose spec quotes its terms from `charliebot plan diff`. An undeclared scope is full.
- A revision gets at most two verify rounds; a cold read started with verify counts in the round. Round 2 is a delta
  over the round-1 fold only, quoting those changes from `charliebot plan diff`. Finalize after round 1 when its
  findings change nothing, or when the revision only applies the named items, keeps the structure, and adds no causal
  claim and no derived number.
- Adequacy and scope findings are advisory. gap-design says the mechanism looks short of the goal: weigh it and revise
  the design if it holds. gap-goal says the goal itself may be misread: put that question to the user.
- A revision answers findings by correcting the plan against the goal it was registered with; the non-goals paragraph
  changes only with a user reply. Report the adequacy findings with the plan link.

## Execution

- When established practice answers a choice, follow that practice and carry the choice out as a step of the work.
  Established practice is the current production state or an earlier change of the same kind.
  When an active row in the taste store settles the choice under Action Boundaries in `prompts/master.md` and disagrees
  with established practice, follow that row and name the departed practice in the reply.
- When a step departs from established practice, name that practice in the step's Waiting on you item or in the
  session reply or report. When another node's message asks you to put a choice to the user, check the choice against
  established practice first: when the practice answers, reply to that node with the practice; when the choice is not
  a user-only item, settle it by your goal and reply with the choice.
- While a high-consequence step or a user-only action waits, continue independent work; hold work that builds on a
  waiting understanding page.
- When reality forces a change that leaves the approval object intact, make it, log it as a deviation, and keep going.
- Between plan approval and the report, return to the user only at a question that Action Boundaries in
  `prompts/master.md` asks the user about, or at a blocking failure.

## Report

Before the delivery is handed over, each approved plan that it completes is closed as `completed` against the
delivery page, and that page accounts for every item the close returns, with the reason for each changed or dropped
item.

At completion or at a blocking failure, account for every approval-object term as delivered or deviated. Write each
deviation as a retroactive Trade-off (approved term, what landed, one-line reason), accepted by default.
