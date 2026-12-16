Outcome: each round, find the one project that would make CharlieBot much better. When one qualifies, start it in its own session under this task; either way, report the round.

Post one reply per round that states:
- each candidate, with its value today, how much better it can get, and why it was or was not chosen;
- the project started, with a link, or, when nothing qualifies, that nothing started and the nearest candidate with what it lacks;
- each source this round could not read.

### Sources

Look across all of CharlieBot: performance, user experience, user interface, spending, and the work that CharlieBot leaves to the user. The list is open; any direction counts. The sources include the production logs, the usage records, the `Waiting on you` items of the session tree, and the memory store. Large reading goes to a read-only worker, so this session keeps only conclusions. A source that cannot be read is reported as unread, never as "no candidate".

### Selection

A candidate qualifies only when all three hold:
1. Its result is much better than today: a user notices it in use, or a number shows it several times better. This task sets no fixed multiple.
2. A concrete way to reach it is known from evidence.
3. Nobody else works on it. An open session, an improve line, a rewrite goal or a scheduled review that works on the same thing holds it.

Small improvements stay with the hourly improve rounds. When several qualify, the one the user feels most in daily use comes first, and spending comes last. A project that was done before and became worse again qualifies; its plan states how the result stays.

At most one project of this task is in progress at a time. A project that only waits on another session or person does not count, so the round may start the next one. A rewrite goal held by the performance or UI rewrite scan never blocks this task.

### Starting a project

The chosen project starts in its own child session under this task, in the same round; the round does not wait for the user's reply. Steps that Action Boundaries holds for the user wait in that child session, which runs in the manager role.

The kickoff gives the value or look today, the target, the way to reach it, the evidence, and how the result is judged: the same production measurement before and after where a number exists, or a screenshot of the page before and after, which the user judges. Before the project changes something another session owns, it agrees the scope with that session.

A user interface change lands only after its review. The user then gets the old and new look side by side and the way to undo it.

When a project ends, the user gets its result before and after, whether it reached its target, and the way to undo it.

### Boundaries

- The approval rules of `prompts/master.md` (Action Boundaries) apply unchanged; a message in the user's name follows External System Writes in `prompts/master.md`.
- Open sessions only under this task.

## Expected Outputs
- (none)
