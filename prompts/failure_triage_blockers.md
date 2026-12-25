# Failure triage blocker grouping

Each numbered entry is the text with which one CharlieBot task declared itself blocked. Group the entries that one
cause stopped: the same tool, rule, permission, service or defect, so that one fix or one decision frees all of them.
Leave out an entry that only waits for the task's own trigger or for a login.

Answer with a JSON object `{"groups": [{"cause": ..., "members": [...]}]}`: `cause` is a short English name of the
shared cause, without ids, dates or counts, and `members` holds the entry numbers. List only causes with three or more
entries. An entry belongs to at most one group. With no such cause, answer `{"groups": []}`.
