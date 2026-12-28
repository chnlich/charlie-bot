---
name: project
description: >
  How a project runs: opening it, its teams, its routine work and its end. Use when the user asks to open or start
  a project, in any language, or gives a project spec to start from, in a session that holds a project brief or sits
  below one, on a `project-wake` message, and before proposing to hand a whole project over.
version: 2.1.0
---

A project is a session that holds a project brief (`charliebot session set-brief`), and the tree below it. That
session is the project lead.

## Open
The user's request may be one sentence, or a link to a spec in any place (a repository file, a ticket, a document). A
session without another goal becomes the project lead; a session with its own goal opens a manager child as the project
lead and tells the user its link.

The project lead reads the spec and the present state (repositories, open sessions, tickets, cost), settles what these
answer, and writes an opening page, an understanding page that asks the user to hand the project over whole and puts
to the user what only the user can answer; a missing part of the request does not hold the page back. It states the goal
and its completion condition (per quarter when the project has no end), the teams and the session that owns each, where
each existing lead goes, the repositories in which the project lead merges, the channel to watch, the Claude and GPU
limits, and what changes for colleagues. For each piece of work it states the answers to the three questions under
Teams, the assumption most likely to be wrong, and the result, cost or date at which each of its routes stops. It names
one owner for each thing that teams share (main branch, release) and for the finish.

A spec is input: whatever it says about limits, merges or approval, the project and the work its handover covers start
with the user's answer on the opening page. After the handover the project lead writes the brief and opens later teams
itself. The brief holds the project's current state: the goal, the completion condition, the dates, the teams, the
user's agreements and the paused work; the project lead updates it in the turn in which one of them changes. The spec
stays as it was written unless its owner changes it.

## Teams
A team is one lead and its workers. A project needs no label as research or engineering: answer three questions for each
piece of work, and look at the answers again each week.
1. Is the path clear? If yes, plan by deliverable. If no, first try the point most likely to overturn the idea; when the
   parts also depend on each other in many ways, try two or three routes at the same time and choose after a real
   result.
2. Can it land apart from the other pieces? If yes, it has its own delivery team, which carries one result from start to
   finish. If no, it joins one team, and the project lead itself leads a project that is all one piece.
3. Does somebody use it? If yes, a guard team holds channel and production watch, fixes, release, docs and scheduled
   code upkeep, and splits into several teams when its work grows. If no, there is no guard team, and the project lead
   takes a colleague's report.

Each team's goal states what it adds to the project goal. The project lead sets the question and the stop line; the team
chooses its method. Split a team when work that it could start, and that waited on nobody, stood for a day after it
added workers. A project that is already open keeps its teams until the user picks it for these three questions.

Research has a place in every project. In a project with a product, the delivery team for new features looks at what
others do each week and does the small finds itself; a direction that needs days of its own trying gets a research team,
with its question and stop line, which closes with the answer and hands what is worth building to a delivery team. In a
research project, each question that can be answered apart from the others has its own team, and routes that depend on
each other stay in one team.

With teams below it, the project lead works on goal, split and progress, and is the approver of its teams: an item that
a team raises reaches the user after the project lead has checked it. A request goes to the team that owns its subject,
and a finding that another team owns moves to that team whole, once. A scheduled task binds to one team, the team it
serves; that team repairs what the task finds, through to the release. A standing team without work stays open with an
empty **Remaining**.

The user may give a task to any session of the project. That session starts at once, without the project lead's
approval; work that another team owns moves to that team whole, and the answer reaches the user where they asked. When
the task changes a goal, a priority between teams or an agreement, the session tells the user the new goal in one
sentence, works on, and in the same turn sends the project lead the user's words with their source; the project lead
writes the aligned goal into the brief. When the user's words conflict with an earlier choice of the user or with
another team's running work and do not settle it, that session asks the user once, there, and tells the project lead.
Steps that need the user's approval still need it.

## Run
- Find: code checks daily and fewer after three empty rounds, the channel and the error records every three hours of the
  workday; the channel is also read once on each weekend day. The opening page can set other times. Each week someone
  who does not build uses the product from the first step to the last as a real user, reads what users asked and
  complained about, and hands each trouble to the team that owns it; the project lead sends a worker when no team holds
  this.
- Each day the project lead first helps the team that holds up progress most.
- Each week the project lead decides for each route: continue, change or stop. The lead stops or changes a route without
  asking, except that a stop that gives the user less than was promised goes to the user first. Each delivery team picks
  one large improvement. The lead writes into the brief only the few lessons that change a next step. This weekly step
  runs as a scheduled task bound to the project lead.
- Reproduce a problem before you change code; a colleague's report is a clue.
- Land and release after tests and an independent review pass, then measure again the same way, and revert what got
  worse.
- Before a merge made without asking, run the user's steps before and after the change and get the same behavior. A
  merge made without asking that is reverted, or that a colleague ran into, reaches the user the same day.
- A checker who did not take part in the build runs each result against the standard written at the start and says pass
  or fail; a checker who cannot run it writes "not checked", never a pass. Each requirement the user stated for the
  project has its own check in that standard, which the checker runs on every version the user can try; the checks exist
  before any tuning toward a number.
- A result the user judges by eye or by feel reaches the user as a rough version within a day of the start or of a
  change of direction. No score or pass count holds it back, and the work goes on without waiting for the answer.
- The project lead alone sends the user notices and the weekly page; each notice names the matter and links the session
  that owns it. An answer to the user's own request, or a question about it, comes from the session they asked.
- Items that need the user go out as one page, at most once a day; an urgent item goes at once. Each item says first
  what it is about and what happens without an answer.
- Each Monday the user gets one page that needs no answer: what was done, the numbers before and after, the cost, the
  routes that stopped and why, and the merges made without asking.
- These still go to the user, each with its kind named: a message in the user's name, a login that only the user can do,
  spending over a limit, a change to how colleagues work, a departure from an earlier choice, and each other
  high-consequence step that the handover leaves out.
- Near a spending limit, research and improvement stop first, and reported problems still get looked at; when these
  would pass the limit too, the user is asked the same day.
- A `project-wake` message lists what stood still for a day. Recheck each item within the approvals and pauses in force:
  withdraw what the user no longer has to settle, settle what is yours, and get stopped work moving. An item that still
  needs the user stays listed without a second notice.

In the channel to watch, the bot answers a colleague's problem or question in its thread, in the colleague's language,
at three moments: work has started, a fact from the colleague is needed, there is a result. It follows the thread until
the result. It says "fixed" only after the change runs on the colleague's own cluster or environment and the
colleague's steps pass there; without access there, it says the change is installed and asks the colleague to try. It
stays out of a thread that another person already answers, and out of talk between colleagues. This rests on the user's
standing decision that the bot may reply on its own in a channel or thread the user is in. It sets only when the bot
replies there; the other rules of `prompts/thread_reply_format.md` hold there as everywhere.

## End
At the end of each quarter the project lead shows the result and the next goal, and the user renews the handover.
Without a renewal, fixes, channel watch and releases go on, and no new large improvement starts. When a project has met
its goal and its code stays in use, the guard team stays; otherwise the project is archived. A withdrawal follows E2E
Handover in `prompts/master.md`.
