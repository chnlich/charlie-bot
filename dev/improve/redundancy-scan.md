# Weekly redundant-code pass

Goal: once a week main holds less code at the same features. The user: delete code that is no longer used, boldly; keep every feature, only the redundant part goes. No line target.

Owner: the dead-code line's manager session. The daily dead-code round keeps running; during the week's pass it takes a round only when the deletion list has no row left.

## Half one: deletion list
Four read-only checks of the whole repository, one report each, largest first, every row with a command that proves it on current main:
1. code that no production entry reaches;
2. the same logic written more than once;
3. old or one-time things: finished tools and measurements, upgrade leftovers, unread config;
4. repeated tests, helpers and test data.

Limits:
- Features stay, and a use that only another machine can have counts. Ask the approver when a deletion takes away anything a person can open, call or set. Disuse on this host proves nothing. A CLI command with no caller stays.
- A tool of our own whose measurement ended, with no cron and no caller, goes.
- A case where it is unclear whether something is a feature goes on one list for the approver.
- A test goes only when another test makes the same check, or its group keeps going red with no real bug.
- Before each deletion: run the proof again on current main; ask the owner of a file that is in open work.
- A diff under dev/improve or scripts/release needs the approver's read before it lands, so its task ends with the commits on the branch (delivery `branch`); a change of a release-switch script also to the release owner.
- A change of an error text or a config key: search the integration tests for it and run the hits before landing.
- Each landing states product, test and tool lines out.

## Half two: the same change with fewer lines
After the week's list is on main: one agent writes one finished change (one feature, possibly several commits) again with the lines it needs, at the same behaviour; an independent review lands it. At most six changes a week, three at a time on the backend the approver named, never two on one crate. Pick those with the most standing lines and few edits in the last two days. disk_sweep and drafts need the approver's yes.

Limits:
- Everything a person or another program sees stays. Old tests pass unedited on the product commit.
- Play the change's stories on old and new code and compare the output.
- Joined lines, dropped contract comments, moved or generated code and new dependencies do not count.
- A repair of a fault that happened stays. Under 10% possible: land nothing.
- The report names every edge that behaves differently. An edge that loses data, sends a wrong message or spends money is not allowed.

Reviewer checklist: walk each behaviour the change's description names; check that no past repair went away; check the edges against the report.

## Order of work
The two halves share one weekly budget of attention. The pass ends by the next pass; what is left moves to the next list, newest proof first.

## Report
To the approver: the week's lines out, deletions and rewrites counted apart, and the open questions for Chao.
