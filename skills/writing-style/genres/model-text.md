# Text a Model Reads

Rules for text that a model reads: prompts, skills, task specs, memory entries, messages to other agents, and
`CLAUDE.md` and `AGENTS.md` files. Load this file before you write or revise such text. This file holds the three
admission checks and the delegation rule for repo rule text, in its section Admission Checks for Repo Rule Text.

A model reads these kinds of text:
- prompts;
- skills;
- task specs;
- memory entries;
- messages to other agents;
- `CLAUDE.md` and `AGENTS.md` files.

Write this text at the level of outcomes, boundaries, and contracts so the agent exercises judgment on the steps:

- State three kinds of rule: the target outcome, the permission or safety boundary, and the system or
  tool contracts that come from outside the code. State each as what to do.
- Use the fewest words that keep each rule's behavior: leave execution steps, command pipelines, HTML slot
  layouts, and sentence phrasing to the agent's judgment; put deterministic checks in the harness (code and
  CLI assertions).
- State rules at the category level so one rule covers the whole fault class, and revise or replace an
  existing rule in place when it fails in practice.
- Name things with plain words and the established terms of the domain.
  The reader then knows each name without a definition.
- Give each concept one name, and use that name every time.
- Before you name a new concept, find the name that the existing text uses.
- Name a rejected alternative only on pages for the user.
- When you remove a rejected alternative, keep its fact: name the exact target or condition.
- Show only the practice itself in examples. Contrasting examples belong to pages for the user.
- A statement of current system state describes what the system does. It states an absent
  feature by what serves in its place.

## Admission Checks for Repo Rule Text

Delegate each change to repo rule text in `prompts/` or `skills/` of the charlie-bot checkout as
`charliebot delegate --task-type implement`, and include these three checks in its Reviewer Checklist:

1. Outcome and boundary: each rule states, as what to do, a target outcome, safety boundary, or
   external contract, and leaves execution steps, command pipelines, slot layouts, and phrasing
   templates to the agent.
2. Category and in-place revision: each rule states a category-level invariant and revises or
   replaces existing rules in place.
3. Harness enforcement: deterministic checks live in code or CLI assertions, and the prompt states
   only the contract.

Host rule files under `$CHARLIEBOT_HOME` follow Direct Work in `prompts/master.md`: a small edit goes in directly, and
a larger one goes to a repo-less worker.

These rules are the single style reference for new text; text that predates them takes them at its next edit.
