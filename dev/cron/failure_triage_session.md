# Failure triage session

Each fire of the failure-triage cron task is one batch.

## Verdicts

- `charliebot triage scan --cron failure-triage` gives the batch's window and verdicts. Each failure belongs to one batch.
- A `call`, `blocker` or `job` row is a repeat: a call refused or failed in many good runs, a cause that stopped several
  tasks, or a scheduled job failing in a row. A defect among them is fixed directly.
- Report each known_pattern signature in this turn's reply, with the LESSONS heading the scan cites.
- Each real_bug, needs_decision or judge_failed signature is one open item: signature, class, count, latest date, one
  example, error text, reason, and recommended action (a fix with its scope, or a LESSONS.md entry).

## Open items

- An item stays open until its recommended action, or the user's answer on it, is carried out. A judge verdict never closes
  it. A repeat of the signature updates its class, count, date and action (a judge known_pattern keeps the cited heading).
- Start a recommended bug fix directly and report it in the batch's reply. Every other item, and each high-consequence step
  of a fix, waits for the user.
- While items wait, keep one Waiting on you item for all of them: it asks for one accepting reply to every recommended
  action and links a page listing each waiting item. An accepting reply answers every open item on the linked page with
  that item's recommended action. A per-item answer overrides the recommendation it names.
- When the user settles an item without a fix, append a LESSONS.md entry quoting the signature key verbatim, so later
  scans class it known_pattern.
- Close a fix item when the live release (the commit the release `current` selects) contains the fix. The signature then
  opens a new item, naming the fix commit, only for an occurrence after the switch to that release. The switch log
  `switch_<YYYYMMDD_HHMMSS>.log` in the server log directory dates it: the file name holds the switch time and its
  `SWITCH COMPLETE` line names the served commit. Its `check cleanup left over` field lists check sessions whose cleanup
  did not finish (`none` when all did); the `WARNING` line before it gives the command that archives each.

## Turn end

End each batch turn with the scan's verdicts, or with one Waiting on you item naming the window and the scan error: a
window without verdicts is scanned again only when the user asks.
