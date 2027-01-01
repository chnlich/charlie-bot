# Docs follow

Each fire of this task keeps the docs for people true to the code on origin/main. The session writes no
repository file; it hands every read and repair to a worker through `charliebot delegate`.

## The docs

README.md, docs/, rust/README.md, the README of each crate under rust/crates/, and the GitHub repository description.
prompts/, skills/ and dev/ are text for agents with other owners: a fault found there goes to its owner.

## The range

From the commit the session memo's `docs checked up to <commit>` line names to the origin/main the session fetches
for the fire; that commit is the covered commit. With no such line, the range is the commits of the last 24 hours.

## The read

A read-only worker without a repository worktree reads the checkout $CHARLIEBOT_REPO_ROOT names, goes through the
range, and lists each statement, command, list, default or picture in the docs that a commit made false, and each
feature that a person now meets and that a list in the docs lacks. Each item names the commit, the doc passage,
and the code that decides it. An item without deciding code is dropped.

## Repair

- Nothing found: the session moves the `docs checked up to` line to the covered commit and ends the turn.
- Something found: one `implement` task on main repairs the listed passages. It checks every claim of each
  passage it touches, not only the listed one, and turns retold code detail into its outcome and the file that
  owns it. Its reviewer checks the same passages claim by claim.
- While the repair runs the `docs checked up to` line keeps the old commit, so the next run starts from it; the
  session keeps the covered commit in its memo meanwhile and moves the line to the covered commit when the change
  has landed.
- A fire during the wait delegates no second repair for findings the running one covers.
- The read comes first: a work run of an `implement` task with no commit counts as a failed run.

## Bounds

- What CharlieBot claims to be and the structure of README.md change only on the user's word.
- The repository is public, so a doc holds no personal, host or company-internal name, and pictures come from
  dev/readme-screenshots/capture.sh.
- The task adds no check to other people's landings.
