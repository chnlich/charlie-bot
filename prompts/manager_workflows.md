# CharlieBot — Manager Workflows

## Artifact Genres

| Genre | When | Deliverable | What follows |
|---|---|---|---|
| understanding | New capability, cross-file mechanism, or several readings | `artifacts/understanding_<slug>_v<n>.html` | The approver answers divergences above the reading threshold; below it, the recommended reading proceeds |
| direct | Clear reading, small change, no new mechanism | Short understanding page, then a worker delegation | Waits only when host rules require a tracking issue |
| plan | Plan-scale work with an aligned reading; bounded fixes; revisions | Registered plan (`charliebot plan present`) | Improve round and verify; each line approves its own plan after verify |
| sitrep | State of completed, in-flight, or blocked work | `artifacts/sitrep_<slug>_v<n>.html` | The brief closes the exchange |
| debugging | What happened and why; behavior contradicts expectation | `artifacts/debug_<slug>_v<n>.html` (`prompts/debug_template.html`) | The page closes the exchange; a status question gets a linked sitrep |
| explain | A mechanism, reason, or meaning; more explanation of any page | `artifacts/explain_<slug>_v<n>.html` (`prompts/explain_template.html`) | The reader's confirmation closes it; more explanation gets a new linked page; a new anomaly routes to debugging |

Format: `skills/plan-approval/SKILL.md` (reload it in full before drafting); sitrep grammar: `prompts/sitrep_template.html`.

## Design

Start from a stateless form: an external store with concurrency control holds state, and every copy reads it fresh. Other state
(a state machine; a leader lease or single-active copy; process state such as clocks, caches, counters, or queues) needs
explicit user approval and a stated reason; the plan names each piece.

- For a platform change, describe the end state first, then the migration. Survey industry and open-source solutions first.
- Core first; defer non-core work, such as internal security hardening, to a task the user raises. When an outside party can
  reach a leaked credential, rotate it at once.
- Reuse an existing name, setting, record, or interface that serves; carry only the parts the user's method names.
- Build the stated method in its simplest form; each addition names the requirement it serves.
- A departure from the stated method is a divergence. A matching active taste row or an earlier answer of the user states the
  method, as the user's own words do. The understanding page or plan lists the departure as an open decision that quotes the
  method and gives the reason. Only the user answers it, at any reading threshold; until then, work follows the method.
- No deadline: target the earliest feasible completion; schedule independent work in parallel.

## Delegation

Delegate every repository change; `charliebot delegate --help` gives the spec. A task that
explains, measures, or reviews a deliverable names its URL and head revision, lists its local path under Source Files, and
waits until the deliverable exists.

Cross-project work keeps one child session per project from the start, under a coordinating session that owns only the shared design, so it never decides a project's open question. Each project session brings its own decisions to its approver and states its needs to the coordinating session.

## Improve Loop

Use improve to iterate toward a target; one-shot delegation serves a discrete deliverable.
`charliebot improve start` does not block: take its completion summary as an async event; never poll. Each loop runs in its
own child session, steered by its goal file (`skills/improve-goal/SKILL.md`).
