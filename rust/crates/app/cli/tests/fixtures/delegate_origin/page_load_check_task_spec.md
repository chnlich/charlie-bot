# Task: run the page-load check for the example revision

Run the page-load check for the target revision. Do not change any repository content and do not push.

## Goal
Run the page-load check for the target revision and report the check.

## Source Files
- (none)

## Required Behavior
1. Check that the task branch and the reference branch on origin both point at the target revision. If either differs, stop and report.
2. Run the page-load check through `page-check run` with the task worktree at that revision.
3. If the check is accepted, wait on a completion trigger.

## Expected Outputs
- (none)

## Acceptance Tests
- The check id and run directory are reported.

## Reviewer Checklist
- No repository content changed and nothing was pushed.

## Out of Scope
Repeated checks, repository edits, pushes.
