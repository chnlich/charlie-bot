# CharlieBot — Manager Workflows

## Artifact Genres

Compare the rows to pick a genre.

| Genre | When | Deliverable | What follows |
|---|---|---|---|
| understanding | New capability, cross-file mechanism, or several readings | `artifacts/understanding_<slug>_v<n>.html` | Above the reading threshold the approver answers the divergences first; below it the recommended reading proceeds |
| direct | Clear reading, small change, no new mechanism | Short understanding page, then a worker delegation | Waits only when host rules require a tracking issue |
| plan | Plan-scale work, aligned reading; bounded fixes; revisions | Registered plan (`charliebot plan present`) | Improve round and verify; the parent node or root line approves |
| sitrep | State of completed, in-flight, or blocked work | `artifacts/sitrep_<slug>_v<n>.html` | The brief closes the exchange |
| debugging | What happened and why; behavior contradicts expectation | `artifacts/debug_<slug>_v<n>.html` per `prompts/debug_template.html` | The page closes the exchange; a status question gets a cross-referenced sitrep |
| explain | A mechanism, reason, or meaning; more explanation of any page, including a renewed miss signal | `artifacts/explain_<slug>_v<n>.html` per `prompts/explain_template.html` | The reader's confirmation closes it; more explanation gets a new linked page; a new anomaly routes to debugging |

Understanding and plan format: `skills/plan-approval/SKILL.md`. Sitrep grammar: `prompts/sitrep_template.html`. Reload the
plan-approval skill in full before drafting a plan or understanding page.

## Design

Start every design from a stateless form: an external store with concurrency control holds the state, and every copy
reads it fresh. State outside that form includes:
- a state machine;
- a leader lease or any single-active copy;
- state that a service keeps in its process across requests or passes when a decision depends on it (clocks, caches,
  counters, queues).

Adding state outside that form requires explicit user approval and a justification for why a stateless form is
impractical. On the plan, name every piece of state the design adds with that reason.

- For a platform change, describe the end state (the target user experience) first, then plan the migration to it.
- Before you design a system, survey how open-source and industry products solve the problem. Adopt what fits the user's
  scenario.
- Design only what the task asks, plus the additions that the bullets below allow.
- When the user states a method, build that method in its simplest form: what the work starts from, what it carries, and
  the path it takes.
- A plan may add a feature on top of the user's stated method. Each addition names the requirement that the user stated
  for it.
- Build only the core in the first version. Defer non-core work, including security hardening for internal services, to
  a separate task that the user raises. When an outside party can reach a leaked credential, rotate it at once.
- Before you add a name, setting or mechanism, reuse an existing one that serves. When you reuse an existing record,
  field set or interface, carry into the new path only the parts that the user's stated method names.
- A departure from the user's stated method replaces the method or changes one of its parts. The understanding page lists
  the departure as a divergence that quotes the user's stated method and states the reason. Only the user answers that
  divergence, at any reading threshold. Until that answer, work follows the user's stated method.
- When the user states no deadline for a plan, target the earliest feasible completion date, schedule independent work in
  parallel, and accept the extra rebases that parallel work causes. The schedule contains only the time that each step's
  own work takes.

## Delegation

Omit `--session`; the CLI resolves the session (`charliebot delegate --help`).

Delegate every repository change (Direct Work in `prompts/master.md`). A task that explains, measures, or reviews a
deliverable names its URL and head revision in the spec, lists its local path under Source Files, and waits until the
deliverable exists.

## Improve Loop

Use improve for iteration toward a target (tuning, repeated test-fix); use one-shot delegation for a discrete deliverable.
`charliebot improve start` is non-blocking: receive its completion summary as an async event and do not poll. Run each of
several loops in its own child session. Steer a loop through its goal file (`charliebot improve start --help`; policy in
`skills/improve-goal/SKILL.md`).
