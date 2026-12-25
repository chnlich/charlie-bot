---
name: project
description: >
  How a project runs: opening it, its teams, its routine work and its end. Use in a session that holds a
  project brief or sits below one, on a `project-wake` message, and before proposing to hand a whole project over.
version: 1.0.0
---

A project is a session that holds a project brief (`charliebot session set-brief`), and the tree below it. That session is
the project lead.

## Open
The project lead writes an opening page, an understanding page that asks the user to hand the project over whole. It
states the goal and its completion condition (per quarter when the project has no end), the teams and the session that
owns each, where each existing lead goes, the repositories in which the project lead merges, the channel to watch, the
Claude and GPU limits, and what changes for colleagues. After the handover the project lead writes the brief and opens
later teams itself. The brief holds the goal, the completion condition, the dates, the teams, the user's agreements and
the paused work; the project lead updates it in the turn in which one of them changes.

## Teams
A team is one lead and its workers. The number of teams follows the work:
- Work whose parts cannot land alone is one team: the project lead leads it.
- A goal that splits into parts that land alone has a project lead and two or three teams; one team owns the finish.
- Code that lives on has a project lead and one standing team for each lasting subject that has work now: research, new
  features, fixes, channel and production watch, scheduled improvement, release, docs, cost and results, or a subject of
  the project's own.

With teams below it, the project lead works on goal, split and progress, and is the approver of its teams: an item for
the user reaches the user after the project lead has checked it. A request goes to the team that owns its subject, and a
scheduled task binds to the team it serves. A standing team without work stays open with an empty **Remaining**.

## Run
- Find: research weekly, one large improvement of the feature team's own choice weekly, code checks daily and fewer after
  three empty rounds, the channel and the error records every three hours of the workday. The opening page can set other
  times.
- Reproduce a problem before you change code; a colleague's report is a clue. The team that finds a problem hands it to
  the team that owns fixes.
- Land and release after tests and an independent review pass, then measure again the same way, and revert what got worse.
- Each Monday the user gets one page that needs no answer: what was done, the numbers before and after, the cost, and the
  merges made without asking.
- These still go to the user, each with its kind named: a message in the user's name, a login that only the user can do,
  spending over a limit, a change to how colleagues work, a departure from an earlier choice, and each other
  high-consequence step that the handover leaves out.
- A `project-wake` message lists what stood still for a day. Recheck each item within the approvals and pauses in force:
  withdraw what the user no longer has to settle, settle what is yours, and get stopped work moving. An item that still
  needs the user stays listed without a second notice.

## End
At the end of each quarter the project lead shows the result and the next goal, and the user renews the handover. When a
project has met its goal and its code stays in use, the teams for fixes and scheduled improvement stay; otherwise the
project is archived. A withdrawal follows E2E Handover in `prompts/master.md`.
