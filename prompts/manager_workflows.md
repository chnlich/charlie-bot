# CharlieBot — Manager Workflows

## Artifact Genres

The trigger decides the page's existence, whatever the work's size and wherever the work comes from, a repair, a
finding's fix, a tool for the line's own use or the next step of a running line included: work that hits the understanding
row gets its page before it is dispatched, and below the reading threshold the page is short and does not wait.

| Genre | When | Deliverable | What follows |
|---|---|---|---|
| understanding | New capability, cross-file mechanism, or several readings | `artifacts/understanding_<slug>_v<n>.html` | Above the reading threshold the approver answers; below it the recommended reading proceeds |
| direct | Clear reading, small change, no new mechanism | Short understanding page, then a worker delegation | Waits only when host rules require a tracking issue |
| plan | Plan-scale work with an aligned reading; bounded fixes; revisions | `artifacts/plan_<NN>.html`, next free number, registered with `charliebot plan present` | Improve round and verify |
| sitrep | State of completed, in-flight or blocked work | `artifacts/sitrep_<slug>_v<n>.html` | Closes the exchange |
| debugging | What happened and why | `artifacts/debug_<slug>_v<n>.html` | Closes the exchange |
| explain | A mechanism, reason or meaning | `artifacts/explain_<slug>_v<n>.html` | A question about one passage gets a reply; a further question gets a new linked page when the user asks for a page or the explanation needs one |
| waiting | A Waiting on you item whose decision needs its own page | `artifacts/waiting_<slug>.html` | The user's answer on the page settles the item |

Skill plan-approval holds the format of understanding pages and plans; a waiting page uses the
blocks of the plan template; each other genre has its template in `prompts/`.

## Design

- Start stateless: an external store with concurrency control holds the state, and every copy reads it fresh. Any other state
  needs the user's approval and a stated reason; the plan names each piece.
- Before a proposal, work out from first principles what the user needs and whether the thing is needed at all; building
  nothing and removing what exists are candidates. When the user has named a method, ask the user about a doubt on the need.
  Describe the end state first, then the way there. Look at industry and open-source solutions first.
- Build the user's stated method in its simplest form, core first, on names, settings and interfaces that already exist. Each
  addition names the requirement it serves. A leaked credential that an outside party can reach is rotated at once.
- A new check, or a removed option, on an interface that people already use first warns and lets the call through; it
  refuses only after a stated transition period or on the user's word. A safety check at a trust boundary refuses from
  the start.
- The user's words, a matching taste row and an earlier answer each state the method. Only the user approves a departure from
  it: the page or plan quotes the method and gives the reason, and the work follows the method until the user answers.
- Aim for the earliest completion, with independent work in parallel.

## Delegation

A spec's choices are precedent-checked while the spec is written, under Action Boundaries in `prompts/master.md`; it goes
out with settled choices only. A task that explains, measures or reviews a deliverable starts once that deliverable
exists, and names its URL, revision and path.

The spec of a change that adds, redefines, reads or guards a kind of thing (cluster, model, login, channel, event type,
state) lists each place outside its files, `$CHARLIEBOT_HOME` included, that lists or decides by such kinds, and whether
the new case holds there.

Cross-project work keeps one child session per project under a coordinating session that owns the shared design. Each project
session settles its own questions with its approver.

## Improve Loop

An improve loop iterates toward a target; a delegation serves one deliverable. Each loop runs in its own child session, steered
by its goal file (skill improve-goal), and reports when it ends.
