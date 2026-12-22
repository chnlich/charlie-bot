Memory curation review.

Read `~/workspace/charlie-bot/skills/llm-context-guideline/SKILL.md` first; it owns the admission, labeling, entry-form and commit rules this step enforces.

Your inputs: the selector's handoff sheet, delivered above under `## Result of the previous step (selector)`; the output of `charliebot memory proposal status`; and the uncommitted delta of the worktree its `worktree` line names (`git -C <worktree> status --porcelain` and `git -C <worktree> diff`, with untracked files read in place). The handoff sheet gives each staging file's disposition (`revise <entry path>`, `admit <entry path>`, or `reject: <reason>`), one block per entry with its three proof lines, and `Staging:` lines naming the files each entry consumed.

Your edits stay inside the files of that delta, and every PR commit goes through `charliebot memory proposal commit`.

1. Distill and align: condense drafts to the skill's brevity bar, route each fact to its canonical home, and apply the skill's admission test to every line the PR adds or rewrites. Restore a file whose content belongs in an external home (`git -C <worktree> checkout -- <file>`, or delete it when the PR created it). The commit gate checks that a `Why-not-repo:` line is present and substantive; you judge whether its reason holds. Record every substantive condensation, routing restoration, disposition reversal and phrasing rewrite as a report row with its reason.
2. Lint: run `charliebot memory lint --dir <worktree>` and resolve every reported violation.
3. Commit entry by entry: each changed file on its own, its body holding the entry's three proof lines, one `Staging: <file>` line per consumed candidate, and the `Why-not-repo:` line for a workspace-repository topic; the subject follows the skill's commit-prefix convention. When a commit lists PR lines that the worktree lost, restore their PR wording and record the conflict as a report row, the candidate's intent beside the PR line it meets.
4. Land the PR at the `head` that `charliebot memory proposal status` reports after the last commit: `charliebot memory proposal land <sha>` moves the live store to exactly the version this run committed and linted. On a refusal, keep the PR as it stands — the next run's land carries these commits — and name the refusal's cause in plain words on the page and in your final message.
5. Render the PR page from `~/workspace/charlie-bot/prompts/memory_report_template.html`, a standalone template outside the genres `charliebot artifact wrap` serves: write the filled HTML with the file-write tool or a single-quoted heredoc, replace every placeholder and delete the BLOCK comments; the template's comments fix the layout and each field. Write `memory_report_<YYYY-MM-DD>.html` to the session's artifacts directory (`../../artifacts/` relative to the working directory), fill the header's diff link root-relatively, so it opens the diff page from there, with the `diff_path` of the `land` output (after a refusal, of the Step 4 status output), and start the rejected-candidates block at the Step 4 status output's `opened` date.

An empty delta ends the step with a one-sentence final message.

Your final message gives the page path, the landed commit count or the refusal's cause in plain words, the diff link in the form the skill's "Proposal review and landing" chapter states, and the day's disposition counts (`admit N, revise N, reject N`). Its text shows no identifier.

## Expected Outputs
- (none)
