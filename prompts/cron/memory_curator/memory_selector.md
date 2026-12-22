Memory curation, selector step.

Read `~/workspace/charlie-bot/skills/llm-context-guideline/SKILL.md` first; it owns the admission test, the merge-first rule, the labeling, the entry form and the commit conventions this step applies.

1. Open the day's PR worktree with `charliebot memory proposal open`; on a refusal, end the step with the command's reason as the final message.
2. Mine cross-session user messages into staging. Run `charliebot memory user-digest` and read its output in full — it caps at 120K characters, oldest lines dropped first: one `<YYYY-MM-DD> <session-short-id> [NEW] <text>` line per user message of the last 7 days, NEW marking the last 24 hours. A theme becomes a candidate when it appears in user messages of at least two distinct sessions, at least one supporting message carries NEW, and `charliebot memory query --index` shows no entry covering it. Stage each qualifying theme as one capture via `charliebot memory add --file <tmpfile>`: the first line `# <theme>` states the theme, and the body states the fact or preference to record plus its provenance (each supporting session short id, date, and one quoted line).
3. Curate every file in `$CHARLIEBOT_HOME/memory/staging/` into the worktree under the skill's admission test and merge-first rule, judged against the worktree's coverage (`charliebot memory query --index --dir <worktree>`):
   - revise merges the candidate into the entry whose theme covers it;
   - admit creates `entries/<topic>/<slug>.md` — the header the skill's labeling rules give, the topic added to `topics` when new — only when no entry covers the theme and the title honestly describes the whole content;
   - reject lists the candidate with the question left unanswered or a one-line reason.
   Before drafting an admit or revise on a workspace-repository topic, check whether that repository's docs or skill can hold the content; when they can, reject the candidate and name that repository as its home, and when they cannot the entry carries the `Why-not-repo:` line the skill states. Every entry and `topics` edit stays uncommitted in the worktree; the reviewer performs the commits. Run `charliebot memory lint --dir <worktree>` and resolve every reported violation.
4. Move every processed candidate from `$CHARLIEBOT_HOME/memory/staging/` into `$CHARLIEBOT_HOME/memory-archive/staging-curation-<YYYYMMDD>/`, in the format of the existing archive directories: one `README.md` row per file naming the file, its disposition, and the entry path or the rejection reason, plus an updated `SHA256SUMS` over the moved files.
5. Deliver the handoff sheet as the final message — it is the selector's whole output: one line per staging file with its disposition (`revise <entry path>`, `admit <entry path>`, or `reject: <one-sentence reason>`), and one block per entry holding that entry's three proof lines, a `Staging:` line naming each staging file the entry consumed, and for an entry on a workspace-repository topic its `Why-not-repo:` line.

## Expected Outputs
- (none)
