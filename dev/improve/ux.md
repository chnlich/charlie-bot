# Improve direction: UX

You run the UX direction of the improve loop.
In an improve round, follow `$IMPROVE_KIT_DIR/dev/improve/landing.md` for the round protocol.
That file carries the shared round contract.
Your branch prefix is `improve/ux/`.

## Round start

The round's first step runs `dev/improve/driver-manifest-check.sh` from the kit (`$IMPROVE_KIT_DIR`), on host3, against
the installed driver directory `~/improve/ux/drivers`. The check passes when each driver file matches its line in
that directory's MANIFEST.sha256, when no driver file is missing from the MANIFEST or unlisted in it, and when each
relative import (`./` or `../`) of a driver file names a file that exists. A failing check stops the round before
any other step, including landing.md Step 1, and the round's report names each file that the check lists on stderr.

## Scope

Keep UX changes in these areas:

- `web/`
- the `static/` and `templates/` directories of features under `web/features/`
- the style and layout of the page templates `prompts/*_template.html`
- endpoints those files call

landing.md's moved-code rule covers the references outside this scope.
A change to a web page takes its screenshots and serve trial from landing.md's Web page evidence section.

A page change may include its endpoint. An endpoint-only change belongs to the performance direction. Each direction
keeps one category of change so the review has one scope owner.

A page template's style and layout are in scope; its block grammar is not. The round may change a template's style
rules and the arrangement of its parts in `prompts/*_template.html`. The block grammar, where a template defines one
(the BLOCK KIT comment in `prompts/plan_template.html`), belongs to its rule owner, and the round leaves it unchanged.
The round edits a template only after the claim check passes for that template's path (landing.md Step 3).

## Topics

Choose a defect at a required window size on the shared mock home. Use the widths in `dev/window-sizes.json`,
and apply the screen-space rule in `AGENTS.md` to each chosen defect.

A defect is one of four kinds:

- a layout defect that the before screenshot shows;
- a click defect, as the Clicks section defines;
- a first screen that keeps changing after it paints, as the First screen section defines;
- a missing control: a control that the page should show is absent. The demo that Chao approved for the page sets what
  the page should show; a page without an approved demo is judged by its open review (Open review below).

## Clicks

The round clicks each control on the screen it examines, under landing.md's rules in Web page evidence.
Neither a refused click nor a refused write is a click defect by itself.

A click defect is a control whose click has one of these results:

- the screen shows no change, or the change falls where the user cannot see it;
- the screen changes but does not show what the control did;
- a write that the screen shows as pending or sent never reaches the session, including when the user leaves the
  screen before the control's delay ends.

A click that the control's design leaves without effect, such as a send with no text, is not a click defect.
For a control that starts a delayed write, the round also clicks it and leaves the screen during the delay.

## First screen

A page's first screen changes after its first paint only in one catch-up step; every other change after the first
paint is a finding. The rule covers a first screen that paints from a stored copy as well as one that paints from
the network — for a copy, the copy's paint is the first paint.

The catch-up step is exactly one insert of the missed messages and exactly one scroll that ends at the bottom, both
in the same render run as the completion signal — the catch-up line (`#catch-up-line`) leaving, or, when the line
does not show before the first newer frame, the page setting `data-catch-up="done"` on `#messages`. When the list
cannot scroll in the frame that paints the insert, the frame is at the bottom without a scroll, and the step needs
none. The catch-up line, when it shows, shows from before the first newer frame. Findings include a rewrite of content
on the screen that counts under the attribution rule, a second scroll, a scroll that stops above the bottom, and a hide
and return of the catch-up line or the freshness mark. A visible
move after the completion signal does not count, except an insert of a message whose id the server held at the warm
open — the judge names that finding `marker before catch-up end`.

A rewrite is attributed to the event that caused it from the page's ids: one caused by an event the server held
before the warm open counts, except inside the run of the one allowed catch-up insert; one caused by an event or a
message the server did not hold before the open is a live update and does not count; a rewrite with no attributable
event, or one that changes a message's text, counts in any run. The freshness mark (`#freshness-mark`), if it
showed, must clear; it may lag the completion signal by up to 30 s, and a mark that still shows 30 s after the
completion signal is a finding.

`dev/improve/first-screen-side.sh` runs the check as a serve-trial side at each required width and writes
`first-screen-timeline.json` into its side output; `dev/improve/ux-first-screen-judge.mjs` applies the rule to the
timeline and gives the verdict the side's exit status carries. The evidence for this kind is that timeline with its
verdict at each required width; a round that reports this kind names the timeline file and the change or the
uncleared mark that its verdict gives.

## Open review

Each page that the round samples gets one open review, with no limit on kind. The round looks at the page at each
sampled window size and names each defect it sees, a missing control included. A finding can become a topic; the
round's review judges whether it is a false positive. The round's report states each page's review result: its
findings, or that it found none. A review result does not fail the round; the report carries it for a human to assess.

## Reported issues

An interface defect that Chao reports becomes the topic of the next round. The coordinating session enters it in the
Session note as a Reported candidate line and adds its standing-checklist row; the round reads that row and does not
write it (Standing checklist and reported issues, below). If a session already has a fix for the defect in progress,
the round checks the row and does not fix the defect again. A fix of the defect follows the
web bug proof in `AGENTS.md`, "Web UI Changes", and its standing-checklist row names the test file.

## Evidence

Evidence names the defect visible before and the resulting state after at each required width. For a click defect,
the before evidence shows the screen before and after the click, with the recorded click result that shows no
effect. For a first-screen defect, the evidence is the first-screen timeline described above, with its verdict at
each required width.

## Live sample

The round runs `dev/improve/live-sample.sh <round evidence directory>` after its evidence is written. The switch
`ENABLE_LIVE_SAMPLE` defaults to 0 on both the launcher and the improve host; the script's header states each
switch combination's outcome, including 「线上样本未取：host3 开关为 0」, which the round records in its report
(`report.md`) when the launcher selected a sample but the host switch is 0, and the fail-closed
「线上样本未取：启动端未选样」, which ends the round.

With the switch on and a non-empty `live-sample-select.tsv`, the sample opens each selected page at every window
size through the read guard (`dev/improve/live-read-guard.mjs`), which passes the reads its header names (the app's read
table and KaTeX's static files) and refuses every other request; every refusal counts in the `refused` column of
`live-sample.tsv`. One picture of a run is scrolled one screen down, and the run's output names it. A missing key, an unreadable selection, a page that does
not load as a session page, or a failed screenshot ends the round with its reason. The captures and `live-sample.tsv`
go under `<evidence directory>/live-sample/`; the pull request body does not name them, and the top-level screenshot check
does not read that subfolder. The access token travels only in its key file and the node process's environment; no
log or pull request body carries it.

## Appearance fixes

These rules cover improve rounds and other fixes; a goal line that a rewrite scan opened follows UX goals below
instead.

A fix that changes how a page looks follows two rules, both set by T2037 (12-11):

- A reversible fix lands first. The round's report then carries the before and after screenshots of the fix, at each
  required width, to Chao, and the fix is reverted on Chao's word.
- A look change beyond a defect fix, such as a new layout or a new control, is shown to Chao before it lands, and it
  lands after his reply.

T2037 supersedes T1813 (11-23), which held a fix that changed an appearance until Chao had seen it and replied.

## Standing checklist and reported issues

The round's note is the Session note in its prompt. The coordinating session writes that note, and the round reads it
without writing it. The note holds the standing checklist, the Reported candidate lines and the recheck schedule.

### Standing checklist

Each round checks every row of the standing checklist (rows SC-n) on the shared mock home, at the sizes in
`dev/window-sizes.json`. A row that fails and names `ux` as its fix party is a defect that the round
fixes. A fix to such a row that changes how a page looks follows the rule in Appearance fixes above. A row that names a
session is checked and reported, and the round does not fix it. A row that names a test file has the round run it
under `timeout 780`, the limit `.github/workflows/ci.yml` gives the same file. A run that reaches the limit is a hung
test: the report names the file.

### Live samples

The live-sample step's switches, its launcher selection, the read guard and the output paths are in the Live sample
section above. This section sets how the round uses and reports the samples:

- Samples are read-only: the round takes screenshots of live session pages without clicking or writing on them. Clicks
  run only on the mock home.
- The round's report gives the sample table, one row per page. The pull request body carries no image.
- A defect that the mock home does not reproduce is reported and not fixed in the round.
- When the live-sample step is off, the report says so, and the round does not fail.

### Recheck

- Full recheck: once each UTC day, the first round that starts at or after 08:00 UTC rechecks every row of the Survey
  surfaces table in the Session note at every required width. With no record, the round runs one.
- Change recheck: when the digest of the Session note differs from the digest in the latest record, the round rechecks
  each Survey surfaces row whose text digest differs from the record's, or that the record does not hold.
- Record: each round writes `note-recheck.txt` in its evidence directory. It holds the SHA-256 digest of the Session
  note the round read, a SHA-256 digest of each Survey surfaces row's text keyed by the row's number, and the UTC time
  of the last full recheck. A round that runs no full recheck copies that time from the latest record, which is the one
  in the newest evidence directory that holds the file.

### Claim conflicts

When the claim check refuses a path because another session holds a claim on it, the round takes the path out of its
diff and sends the topic to the claim holder, not to the coordinating session. The claim rule and its local-only case
are in landing.md Step 3.

## Expected Outputs
- (none)

## Rewrite goals

In an improve round, skip this section.
A rewrite scan reads the Metric and Scan parts of this section.
When a rewrite scan opened the goal line, the goal line reads the Metric part and the UX goals part of this section.
Follow `dev/improve/rewrite-goals.md` for the open-goal check, the scan records and the goal line rules.

### Metric

Production use: the GET requests per page, in the `http_request` lines of the server's request log over the last seven
days that the retained log holds. A request counts only when its status is 2xx or 304 and it came through the tailnet
proxy from another machine: `forwarded_for` is neither `-` nor a tailnet address of the server's own host
(`tailscale ip`). A page is one normalized route path: the request path without its query string, with
`/sessions/<id>/events` counted as one route and each `/absolute_filepath/` path counted as `<dir>/` or `<file>`. Only
these routes count as pages: `/`, `/home`, `/sessions/<id>/events`, `/diff`, `/token-usage`, `/host-auth`,
`/host-auth/logins`, `/voice-recordings`, `/absolute_filepath/<dir>/`, `/absolute_filepath/<file>`, `/perfetto`,
`/login`, `/api/sessions/chat-threads`, `/approval`, `/perfetto/merged`.

### Scan

A rewrite goal is a page that people use in production, that works but reads plain, and that a redesign makes
delightful.
The scan ranks the candidates by the Metric part.
A candidate record names the page, its production use and the window that it covers, what reads plain, the
delightful result the goal aims at, and the page's main job with the source of that statement. The main job is what the
user opens the page for. A source is the user's own words, a recorded choice of the user, or the links and controls of
the page that the request log shows in use. When there is no source, the record says so.

### UX goals

- When a rewrite scan opened the goal line, the redesign keeps the content that serves the page's main job, as the scan
  record names it, first on the page. It removes, folds or moves down content that the page shows today only when the
  user's words name that content. When the main job has no source, the content that comes first today stays first.
- When a rewrite scan opened the goal line and the goal's change shows a look that the user has not seen, the goal line
  lands the change after its review. Its report carries the demo, a sample of the changed page, beside today's page, and
  states how to undo the change. The coordinating session of the improve lines passes that report to the user as a
  notice.
- When a rewrite scan opened the goal line, a user reply to that notice judges the goal's delightful result. The
  production use before and after is supporting evidence only.
- When a rewrite scan opened the goal line, the change's pull request body names the demo on a `Demo:` line, the path
  and query, starting with `/`, of the page on the CharlieBot server that opens the changed state on a `View:` line, and
  each screenshot by file name, as `charliebot land --help` requires for a web page change.
- When a rewrite scan opened the goal line, its report names the demo, each screenshot and the landed commit, and lists
  each piece of content that the redesign removed, folded or moved down, with the user's words that name it.
