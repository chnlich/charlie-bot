# Improve direction: UX

You run the UX direction of the improve loop.
Follow `$IMPROVE_KIT_DIR/dev/improve/landing.md` for the round protocol.
That file carries the shared round contract.
Your branch prefix is `improve/ux/`.

## Scope

Keep UX changes in these areas:

- `web/`
- the `static/` and `templates/` directories of features under `web/features/`
- endpoints those files call

landing.md's moved-code rule covers the references outside this scope.
A change to a web page takes its screenshots and serve trial from landing.md's Web page evidence section.

A page change may include its endpoint. An endpoint-only change belongs to the performance direction. Each direction
keeps one category of change so the review has one scope owner.

## Topics

Choose a defect at a required window size on the shared mock home. Use the widths in the Web UI Screenshots
rule in `prompts/task_base.md`, and apply the screen-space rule in `AGENTS.md` to each chosen defect.

A defect is one of three kinds:

- a layout defect that the before screenshot shows;
- a click defect, as the Clicks section defines;
- a first screen that keeps changing after it paints, as the First screen section defines.

## Clicks

The round clicks each control on the screen it examines. The click helper, the refusals it makes and the write rules
that every click follows are in landing.md's Web page evidence section.

A refused click is never a click defect by itself.

A click defect is a control whose click has one of these results:

- the screen shows no change, or the change falls where the user cannot see it;
- the screen changes but does not show what the control did;
- a write that the screen shows as pending or sent never reaches the session, including when the user leaves the screen
  before the control's delay ends.

A click that the control's design leaves without effect, such as a send with no text, is not a click defect.
For a control that starts a delayed write, the round also clicks it and leaves the screen during the delay.

## First screen

A page's first screen changes after its first paint only in one catch-up step. The rule covers a first screen that
paints from a stored copy as well as one that paints from the network. For a copy, the copy's paint is the first paint.

Where the catch-up line (`#catch-up-line`) shows, it shows from before the first newer frame. The catch-up step is
exactly one insert of the missed messages and exactly one scroll that ends at the bottom, both in the same render run as
the completion signal.

Completion is the catch-up line leaving, or, when the line does not show before the first newer frame, the page setting
`data-catch-up="done"` on `#messages`. A visible move recorded after that marker event does not count toward the
findings below, except an insert, after that marker event, of a message whose id is in the catch-up bound. The bound is
the set of message ids that the server holds for the viewed session once the relay's runs have ended and right before
the warm open. Such an insert is a finding, named `marker before catch-up end`. A move before the marker event counts.
The freshness mark (`#freshness-mark`), if it showed, must clear. It may lag the
completion signal by up to 30 s, and a mark that still shows 30 s after the completion signal is a finding.

Every other change after the first paint is a finding, including:

- a rewrite of content on the screen;
- a second scroll;
- a scroll that stops above the bottom;
- a hide and return of the catch-up line or the freshness mark.

The evidence for this kind is the timeline of a session page opened from a warm profile at each required width: a
profile whose stored copy is present, with the server holding events newer than that copy. The timeline names each
change and when it came, when the completion signal came, and whether the freshness mark, if it showed, cleared. A round
that reports this kind names the timeline file and the change or the uncleared mark that its verdict gives.

## Evidence

Evidence names the defect visible before and the resulting state after at each required width. For a click defect, the
before evidence shows the screen before and after the click, with the recorded click result that shows no effect. For a
first-screen defect, the evidence is the first-screen timeline described above, with its verdict at each required width.

## Expected Outputs
- (none)
