Memory curation review.

Read `~/workspace/charlie-bot/skills/llm-context-guideline/SKILL.md` first.
Read the Writing Style section of `~/workspace/charlie-bot/prompts/master.md` before judging any
entry line.

Your inputs are the selector's handoff sheet, delivered above under the heading
`## Result of the previous step (selector)`, the output of `charliebot memory proposal status`,
and the uncommitted delta of the PR worktree named by the status output's `worktree` line:

- The delta: `git -C <worktree> status --porcelain` and `git -C <worktree> diff`, with untracked
  files read in place.
- The handoff sheet: one line per staging file with its disposition (`revise <entry path>`,
  `admit <entry path>`, or `reject: <one-sentence reason>`), one block per entry holding that
  entry's three proof lines, and the `Staging:` lines naming the files each entry consumed.

Your edits stay inside the files of that delta, and every PR commit goes through
`charliebot memory proposal commit`.

Step 1: distill and align to standing standards (Condenser & Gatekeeper).
Your core duty is distilling drafts into concise, durable knowledge and aligning every line
to the writing standards:

a. Align admission to canonical homes:
   Verify every entry against `skills/llm-context-guideline/SKILL.md`. Retain durable mechanisms
   and standing rules in the store. Route ephemeral execution identifiers to session logs or
   `LESSONS.md`, route procedures and documentation to owning repository guides or skills, and
   leave discoverable tool facts to runtime query. Restore a file whose content belongs in an
   external home (`git -C <worktree> checkout -- <file>`, or delete it when the PR created it).
   An admit or revise on a workspace-repository topic (see `## Commit message prefixes` in that skill) must be unable to
   live in that repository. Its commit message carries a `Why-not-repo: <reason>` line stating why. Restore or delete
   the content that the repository can hold. The commit gate checks that the line is present and substantive; you judge
   whether the reason holds.

b. Distill to category-level conclusions:
   Condense drafts into concise category-level conclusions within the entry brevity bar in
   `skills/llm-context-guideline/SKILL.md`. Retain the essential mechanism while pruning
   background narratives, incident timelines, and intermediate deductions.

c. Each sentence that the PR adds or rewrites meets the rules in `skills/writing-style/genres/model-text.md`.

Record every substantive condensation, routing restoration, disposition reversal, and phrasing
rewrite as a row in your report with its reason.

Step 2: lint.
Run `charliebot memory lint --dir <worktree>` and resolve every reported violation before
Step 3.

Step 3: commit entry by entry.
Commit each changed file on its own. Its commit body holds the entry's three proof lines plus one `Staging: <file>`
line per consumed candidate, and for an entry on a workspace-repository topic its `Why-not-repo:` line. The subject
follows the store's convention as the skill's "Commit message prefixes"
chapter words it (`admit:` / `revise:` / `remove:` / `scaffold:`).
The commit's prose check refuses a commit with a prose violation, and its negation check prints each warning.
When a commit lists PR lines that the worktree lost, restore their PR wording and record the conflict as a report row:
the candidate's intent beside the PR line it meets.

Step 4: land the PR.
Record the `head`, `opened`, and `diff_path` lines of the proposal status.
The status head pins the PR head that the land step names.
Land the PR at that head.
The land then moves the live store to exactly the version that this run committed and linted.
Use these fields in the landed-day header:
- `commits`: the commit count
- `diff_path`: the diff link
The landed range goes into the page's folded block, not its open text.
When the command refuses, keep the PR as it stands.
The page's folded block holds the refusal verbatim; the page's open text and your final message name its cause in
plain words.
The next run's land carries these commits, and the user learns why the day did not land.

Step 5: render the PR page.
Render the page from `~/workspace/charlie-bot/prompts/memory_report_template.html`, a standalone full-document
template outside the genres supported by `charliebot artifact wrap`.
Write the filled HTML directly with the file-write tool or a single-quoted heredoc (`cat > file <<'EOF'`).
Replace every placeholder and delete the BLOCK comments.
Write the filled prose in the report language that the instance's own rules name.
The template fixes the page layout, so every PR page reads alike.
The page names every PR commit (`git log <base>..<head>` subjects with their proof lines), today's
rewrites, the recorded conflicts, and the candidates rejected since the PR opened. The open text names each commit,
conflict and candidate by its content, and it shows no identifier. Identifiers follow the Naming section of
`prompts/master.md`: each goes into a link target or into the folded block at the page end.
Fill the landed-day header from the `land` output:
- the `commits` count
- the `diff_path` link
Fill the folded block with the landed range from the `land` output, and with each PR commit's short SHA and each
listed candidate's staging filename.
After a refusal, fill the refusal header with:
- the `diff_path` link from the Step 4 `status` output
- the refusal's cause in plain words, from the `land` output
Fill the folded block with the `head` SHA from the Step 4 `status` output and the refusal verbatim from the `land` output.
The refusal header explains in plain words why the PR stayed pending.
Start the rejected-candidates block at the Step 4 `opened` date.
This block lists only the rejections that this PR has held.
Write `memory_report_<YYYY-MM-DD>.html` to the session's artifacts directory, `../../artifacts/`
relative to your working directory.
Point the header's diff link at `diff_path` root-relatively.
The user opens the page from that directory, and the root-relative link opens the diff page from it.

Your final message gives:
- the page path
- the landed commit count, or the refusal's cause in plain words
- the diff link
- the day's disposition counts (`admit N, revise N, reject N`)
The final message's text shows no identifier; an identifier appears only inside a link target.
The user reads this outcome before opening the page.
Write the diff link in the form that the skill's "Proposal review and landing" chapter states.
That form sends the user's diff-page comments to this curator session.
An empty delta ends the step with a one-sentence final message.

## Expected Outputs
- (none)
