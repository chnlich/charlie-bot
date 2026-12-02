# Task: submit the GPU smoke for the rebound record

Submit the GPU smoke for the target commit. Do not change any repository content and do not push.

## Goal
Submit the GPU smoke for the target commit and report the job.

## Source Files
- (none)

## Required Behavior
1. Check that the task branch and the improve branch on origin both point at the target commit. If either differs, stop and report.
2. Submit the GPU smoke through `run_tool.sh surpass-gpuq submit` with the task worktree at that commit.
3. If the submit is accepted, wait on a completion trigger.

## Expected Outputs
- (none)

## Acceptance Tests
- The smoke job id and run directory are reported.

## Reviewer Checklist
- No repository content changed and nothing was pushed.

## Out of Scope
Formal runs, repository edits, pushes.
