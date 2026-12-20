---
name: plan-approval
description: Sets who approves CharlieBot work and how, with the approver the body names. Use only when the CharlieBot master offers or starts new repository work, produces an understanding page, presenting a plan, receiving plan feedback, or preparing to delegate implementation.
user-invocable: false
---

## Scope

- This skill governs a line's plan approval. The line approves its own plan. Its approver, the user or the parent node
  named in its body, answers the understanding page that waits and judges the delivery. A delegated task is already past
  plan approval.
- Plan approval and runtime delegation authorization are separate boundaries. The
  approval interaction approves the settled plan terms; the runtime gate judges each
  later `/delegate` or `/improve` request.
- A delegated worker, reviewer, or improve-loop worker does not present another plan;
  it follows its delegated task contract, and it still stops and reports a blocker, contract conflict, or required
  scope expansion.
- A child whose approver is its parent node sends only what its line cannot settle, as Between Agents in
  `prompts/task_manager.md` states, and keeps Waiting on you empty. The parent handles each escalated item as the
  Status Block of `prompts/master.md` states.

## The principle

Action Boundaries in `prompts/master.md` and the host's resident memory entries in `$CHARLIEBOT_HOME/memory` set the
approval boundary of each step.
The user takes off each high-consequence step before it runs.
The agent tree carries out each reversible step and design choice that it settles for the user directly, and names
what changed in the session reply or report, with no undo and no invitation to object.
The line's approver answers the reading on each understanding page that waits (Understanding section)
before work builds on it. Each line approves its own plan after verify.
The approver is the user, or the parent node for a child whose reading the user has reviewed or that an e2e handover
covers (`prompts/master.md`, `prompts/task_manager.md`).
The user also gives each explicit user approval that a rule requires, and reviews the delivered product.

**approval object = sections 1 and 3 + 4.1 Schema + resolved Trade-offs + entries
promoted from Other Details.** Plan approval covers these exact terms. The `BLOCK KIT` comment
in `prompts/plan_template.html` is the canonical grammar for the plan surface; do
not restate it here.

## Understanding

An understanding page lists the divergences of a request that admits several readings. The trigger for each page is
Intent First in `prompts/master.md`; improve rounds follow their direction file. The page exists whenever the trigger
holds, whatever the work's size.

The judgment, conclusions and text of an understanding page or a plan are the line lead's own, never a worker's:
large-material reading may go to read-only workers or subagents, which return their conclusions in small material for
the lead to write the page from.

- The page is `artifacts/understanding_<slug>_v<n>.html`, reusing the head and style of
  `prompts/plan_template.html`. Its `main` opens with the requester's words and their restatement, as
  `skills/file-server/SKILL.md` (Page Opening, Height and Folding) states. Five blocks follow: goal in one sentence carrying the why one level up; the
  deliverable through one concrete worked example and one figure, which for a request that changes what a CharlieBot
  web page shows is a demo of the changed page beside today's page, as a static picture or a clickable HTML page, with
  real content at each window size that `charliebot land --help` lists; acceptance criteria, each a trigger condition
  and an observable result in the page's natural language; non-goals; numbered divergences rendered as `div.fork` blocks,
  each carrying its options and their consequences outside folds and the fork grammar's folded explainer (block kit
  section 5, `prompts/plan_template.html`).
- Each understanding page carries one `p.tracking-issue` paragraph outside every fold. It names the existing issue to
  reuse or the place where a new issue is created, or it states that host rules require none. When host rules require
  an issue, the approver's answer on that paragraph releases the tracker writes and the build, whatever the reading
  threshold, and the approver chooses the issue. Once the ticket exists, carry its identifier as a header meta chip on
  the understanding page and the plan.
- Don't guess: show every unstated point where different readings lead to different designs on the page, and never
  silently pick a reading. When an active row settles a point under Action Boundaries in `prompts/master.md`, write
  that point as one line of the page's settled block (`details#settled`, `prompts/plan_template.html`). Write each
  other point as a numbered divergence.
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
- Map each outcome that the request names to a deliverable or a divergence.
  State the share of the problem that the deliverable covers.
- No how: an understanding contains no implementation mechanisms or technology choices;
  design content belongs to the subsequent plan.
- Facts before design: when the fix follows from why something happened, settle the
  root cause before drafting and state the case for it in one block between goal and
  deliverable, each claim carrying its evidence anchor.
- Share the page with the line's approver.
  The approver then corrects a misread request before it costs a build.
- Apart from the tracking-issue answer, an understanding page waits for its approver only when the estimated work
  exceeds about one worker-day (8 hours of worker time) or its result reaches other people (the reading threshold).
  This applies to root lines and child lines alike.
  A page whose approver is the user waits only while no e2e handover covers its reading (`prompts/master.md`).
- Below the reading threshold the page is short and does not wait for its approver (the tracking-issue answer
  excepted). The page is written before dispatch, and dispatch does not wait for the page's sharing or its
  page-sharing checks: the checks of `skills/file-server/SKILL.md` run before sharing, and the page is shared
  after dispatch. The line proceeds on the recommended reading, and its delivery lists each divergence and the
  other reading it did not take. A short page gets no independent reader round before dispatch.
- For a departure from the user's stated method, follow the Design section of `prompts/manager_workflows.md`.
- Before drafting, read the current system behind each option and acceptance criterion: the code and config it touches,
  and the earlier user decisions of the line. Check the proposal premises in `skills/file-server/source_check_spec.md`
  against that evidence, and use this read to judge whether each option and criterion can stand.
  While the page waits, continue read-only research for the plan.
- When the approver is the user and the page waits, list the page as one Waiting on you item.
  When the approver is the parent node and the page waits, send the page's divergences to the parent (Scope section).
  The parent then answers them from the reading that the user approved for the parent's line.
- The approver answers the divergences on the page.
  An unmentioned divergence keeps its recommendation.
- After the approver's reply on the page, in any wording, continue the line on the answered reading.
  One reply then releases the line, with no special approval word.
- The plan registry, the plan verify round, and plan approval start with the plan
  that follows the page.
- External system writes follow the master prompt's External System Writes rule.
- Before sharing, the understanding page passes its mechanical assertions and the page-sharing checks that
  `skills/file-server/SKILL.md` owns: the Source Check, the Taste Check when it holds an open decision, and the Cold-Read
  Gate with the originating request as the trigger. That skill sets their timing.
- The plan carries the understanding page's file path as a header meta chip;
  section 1 states the goal in its own words, and each term in it is explained where it first appears. Terms the user
  wrote pass.
- Page height and folding follow `skills/file-server/SKILL.md` (Page Opening, Height and Folding); each divergence keeps its
  question, options, and consequences visible, with its full rationale in the folded explainer.

## Plan

- The plan's judgment and text are the line lead's own, under the authorship rule of the Understanding section.
- Research the codebase first; present the plan as a decision surface following the template block kit, with numbered
  Trade-offs for the questions that Action Boundaries in `prompts/master.md` keep with the user. Settle each other
  reversible design choice on its recommendation, and write it as an Other Details entry with its reason.
- Contract text (rule sentences the plan lands verbatim in prompt docs, skills, or task
  specs) is drafted to the standing-reality form before `charliebot plan present`, and each
  block passes the three prompt-admission checks in `skills/writing-style/genres/model-text.md`.
- Render the artifact per the USAGE note atop the BLOCK KIT comment in `prompts/plan_template.html`.
- Run the Cold-Read Gate of the file-server skill with `--genre plan`.
- Register before presenting via `charliebot plan present` (verbs per `charliebot plan --help`). The artifact's status
  chip is a presentation-time snapshot; the plan registry is the live truth. Record the code baseline when the plan pins
  one.
- An improve-loop plan follows this same contract; its approval object covers
  repo, goal, iterations, work branch, and merge-back — loop parameters with reasonable
  alternatives (iteration count, merge-back) make natural Trade-offs.
- A plan whose task specs guide worker implementation checks its design against the Coding Principles in
  `prompts/task_base.md`.
- Keep the decision, necessary scope, and acceptance visible; put operational history in `$CHARLIEBOT_HOME/LESSONS.md`,
  and put supporting detail behind links or folds.
- A chat reply about a plan answers the question in at most five bullets and gives the page link.
  Detail stays on the page.

## Feedback

- Replies that touch the plan are feedback, not approval: Trade-off resolutions by
  number, added constraints, questions, changed terms.
  Fold each into the plan, and register the revision with `charliebot plan amend --note <why this version differs>`.
  The body stays the complete current design and carries no revision marks; the reader gets the differences from
  `charliebot plan diff`. Continue the line after following the revision rule in Verify.
- A style finding on one passage stands for its pattern: sweep the whole artifact for that
  pattern and fold every fix into the same revision.
- When the user names a text change for review, a change touches the user's schema, or the delivery of an option lands
  rule text that decides what requires approval, show the original text beside its diff. In each case, write every
  command out in full.
- Only a user reply changes the goal. Section 1 of each version keeps the words of its lineage's most recent
  registered version; `plan amend` refuses a candidate whose section 1 differs from those words.
- A lineage first registered before the `plan amend` section 1 check took effect keeps the section 1 and non-goals
  paragraph it landed with; verify does not report them against its first version.
- A user reply that changes section 1 starts a new lineage. The new lineage's source names the replaced lineage's
  first version; verify checks the new first version against it. A lineage keeps its first version's form: later
  versions retain `p.non-goals` when it exists in the first version, and add none when it does not.
- When the user asks to control an Other Details entry, promote it; it joins the
  approval object. At approval, each unmentioned Trade-off that the approval covers takes its
  recommendation. Each decision that only the user makes then stays with the user.

## Approval

- Carry a line's work to delivery on its reading, and pause at high-consequence steps that wait for a take off.
  The reading is the answered understanding page, or the recommended reading when that page does not wait.
- For a reversible design choice, take the recommended option and name each alternative in the report.
- A user message in a running line is feedback.
- A request to stop, in any wording or language, or a cancel stops the line.
- Each line approves its own plan after verify.
- The line's approval covers the plan terms other than decisions that only the user makes.
- A plan revision or fix round that changes a look is approved by the parent with a new demo, judged against the demo on
  the understanding page and the user's words that the change answers; the user's notice shows both demos, and waits for nothing. A fix round that answers a complaint about a look quotes the user's words.
- Each other decision that only the user makes waits for the user's answer in the child's session.
- Before each high-consequence step, ask the user for a take off that names the step. On a page, the text of each option
  whose delivery includes such a step names that step.
- A pre take off names lines and steps ahead of time. It holds until those lines deliver.
- Before a take off, state the goal, blast radius, and undo plan.
- For a deletion, list each path and its size. Send each rule or code change that other nodes follow to their managers.
- Recheck every cited number and attach its result so the user can approve a step that already works.
- Give the user a diagram or worked example and list the alternatives with their consequences in one read.
- Under a Linear ticket, post one comment per plan lineage or direct change, following the Write language rule in
  `skills/linear/SKILL.md`. The comment states the landed design, the resolved choices and the commit. Work without a
  ticket posts nothing, and the plan stage never creates a ticket. The write follows the master prompt's External
  System Writes rule.

## E2E Handover

The master prompt (E2E Handover) holds the approval boundary. This section holds its procedure.

- The full operator turn that receives an e2e handover creates a manager child for any work that needs turns after the
  current one. That turn may run in any session, including one tied to a thread with other people's messages. The child
  listens to no thread, so its later rounds need no operator message, and it takes its direction from the operator's words
  and the handover alone.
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

- A plan reaches the user only after it passes its mechanical assertions, is registered in the plan registry, completes
  one Improve round, passes verify and cold read (plus the Taste Check of the file-server skill when it holds an open
  decision) started in the same turn, folds the findings under the rules below, and receives plan approval.
- The Improve round runs once per plan lineage, on its first registered version: the line's manager answers the
  page's Improve request (`web/static/js/reply_shortcuts.js`, kind `improve`) itself. Section 1 and the resolved choices
  stay fixed, and doubts about them become questions for the approver. The round ends with an amended version that
  adopts a candidate design that beats the current one, or with the manager's statement that none does.
- Verify is a read-only repo-less delegation on a registered plan. It checks fidelity, scope (the ruler in
  `prompts/verify.md`), and adequacy (whether an accurate, implemented design entails the outcome section 1 claims).
- A verify task's Source Files section names the lineage's first version, the understanding page when one exists,
  and, when a new lineage replaces an old one, the replaced lineage's first version.
- Requester Words names the originating request and each session whose user replies extend the ruler, by session id
  and user-event kind. The manager chooses these sessions; the worker reads all user replies only from those named
  sessions. Neither the rule nor the code proves that the manager's list is complete.
- Verify also checks each wait, test and user question against the requirement it protects
  (`prompts/manager_workflows.md`, Design section) and against Action Boundaries in `prompts/master.md`, and checks each
  rule change against the three prompt-admission checks in `skills/writing-style/genres/model-text.md`. A step that names
  no requirement, a wait or user question on a step that Action Boundaries let proceed directly, or a rule change that
  fails a check, is a finding. The line answers a finding on such a wait or question by settling the choice and naming it.
- The initial plan is revision one; versions between triggers share a revision. User feedback or a design change outside
  a findings fold starts a new revision; keep verify and cold-read folds in the current revision.
- Run verify round 1 on each revision, as full for a lineage's first revision. For a later revision declare delta or
  full, and declare full when the structure changes; a delta spec quotes its terms from `charliebot plan diff`.
  Verify an undeclared scope as full.
- Run at most two verify rounds on a revision: round 1 as declared, then round 2 as delta over the round-1 fold only,
  quoting those changes from `charliebot plan diff`. A cold read started with verify counts in that round. Finalize
  after round 1 when its findings change nothing, or when the revision only applies the named items, keeps the
  structure, and adds no causal claim and no derived number. Otherwise run round 2, fold its findings, and finalize,
  with no third round.
- Every round measures with the same yardstick: the spec's Goal quotes the registered version's section 1 by path,
  and the spec's Requester Words names the sessions whose later replies extend the yardstick.
- Adequacy and scope findings are advisory. gap-design: says the mechanism looks short of the goal; weigh it and
  revise the design if it holds. gap-goal: says the goal itself may be misread; put that question to the user.
- A revision answers findings by correcting the plan against the goal it was registered with. Section 1 keeps the
  words of its lineage's most recent registered version; `plan amend` refuses a change to them. The non-goals
  paragraph changes only with a user reply. Report the adequacy findings when you send the user the plan link.

## Runtime delegation authorization

The runtime gate admits a delegation when the calling node is an open manager and every
ancestor on its task chain is open.
Its definitions live in `rust/crates/runtime/store/src/task_tree.rs` (`check_task_authorization` and `runtime_gate`).

## Execution

- Classify each step by Action Boundaries in `prompts/master.md` and the host's resident memory entries before it runs.
- When established practice answers a choice, follow that practice and carry the choice out as a step of the work.
  Established practice is the current production state or an earlier change of the same kind.
  When an active row in the taste store settles the choice under Action Boundaries in `prompts/master.md` and disagrees
  with established practice, follow that row and name the departed practice in the reply.
- When a step departs from established practice, name that practice in the step's Waiting on you item or in the
  session reply or report.
- When another node's message asks you to put a choice to the user, check the choice against established practice first.
  When the practice answers the choice, reply to that node with the practice.
  When the choice is not a user-only item, settle it by your goal and reply to that node with the choice.
- When a high-consequence step waits for a take off, list it as one Waiting on you item, and continue independent
  work in the same turn.
- List each action that only the user can perform (an approval in another system, or information that only the
  user holds) as one Waiting on you item; a browser login waits through its login watch.
- Hold work that builds on a waiting understanding page until the approver answers the page.
- When reality forces a change that leaves the approval object intact, make it, log it as a deviation, and keep going.
- Between plan approval and the report, return to the user only at a question that Action Boundaries in
  `prompts/master.md` keep with the user, or at a blocking failure.

## Report

- At completion or at a blocking failure, account for every approval-object term as delivered or deviated.
  Write each deviation as a retroactive Trade-off (approved term, what landed, and one-line reason), accepted by default.
- For each reading below the reading threshold and each design choice that the agent made for the user on its
  recommendation, name the choice and the alternative it did not take, and stop there. A choice the user picked gets none.
- Name each delivered change that the agent chose itself, and stop there: no undo.
