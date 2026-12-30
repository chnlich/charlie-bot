# Rewrite goals: shared rules

This file holds the rules that a rewrite scan and a goal line share, in both directions. Each direction's
`## Rewrite goals` section keeps its own Metric and Scan parts and points here. An improve round does not read
this file.

Terms:

- An improve line is the session that a direction's hourly task binds: the `session_id` of `improve-<direction>.yaml`
  in the cron task directory of the profile home (`$CHARLIEBOT_HOME/config.d/cron.d`). A rewrite scan can run under
  another session.
- A goal line is a child of an improve line that works on one rewrite goal.
- A goal ends when it is met, missed or dropped.

## Open rewrite goal

A direction holds an open rewrite goal when its improve line has a direct child whose name starts with `Rewrite goal`
and that is not archived. Every such child counts, whatever its origin: a goal line moved in from another line holds the
slot too.
The children counted are those of the improve line, whatever session runs the scan.
Count the children across every page of the server's session tree.
When the task file that names the improve line cannot be read, the run stops with an error that names that file.
When the session tree cannot be read, the run stops with an error that names the failed read.
A failed read is never a reading that the direction holds no open rewrite goal.
When the direction holds an open rewrite goal, its improve line opens no goal line.

## Scan records

A rewrite scan sends no message. Its record begins with the line `Rewrite scan record:` and then gives one result:

- When the direction holds an open rewrite goal, the record names that goal line, and the scan ranks no candidate.
- When a candidate qualifies, the record gives that candidate, with the fields that the direction's Scan part lists.
- When no candidate qualifies, the record names the nearest candidate and the criterion it misses.

A record that gives a candidate reaches the improve line, which opens the goal line: a session other than the improve
line that receives such a record passes it to the improve line.

When the production source in the direction's Metric part cannot be read, or holds no reading in the window, the scan
stops with an error that names the source. An unreadable or empty source is never a reading of no candidate.

## Goal line runs

- When a rewrite scan opened the goal line, the goal line reads this file and the parts of its direction's
  `## Rewrite goals` section that the section names for goal lines.
- When a rewrite scan opened the goal line, its work runs as ordinary delegated tasks of the goal line, and no such task
  is an improve round.
- When a rewrite scan opened the goal line, its compiles, tests and perf trial runs follow what AGENTS.md's Test and
  Verification section and `dev/poor-network/README.md` state.
- When a rewrite scan opened the goal line, its change is an implement task that lands through `charliebot land`.
- When a rewrite scan opened the goal line, its acceptance is judged on the production values of the Metric part, read
  before and after the change.
- When a rewrite scan opened the goal line, its report gives those production values before and after, their ratio, and
  the end the goal reaches: met, missed or dropped.
- When a rewrite scan opened the goal line, its pull request title and body state numbers and file names only. Session
  ids, host paths and production content stay out of them.
- When a rewrite scan opened the goal line, its archive mode is self, so the goal line archives its own task when
  the goal ends, which frees the slot.
