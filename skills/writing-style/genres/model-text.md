# Text a Model Reads

Rules for text that a model reads: prompts, skills, task specs, memory entries, messages to other agents, and
`CLAUDE.md` and `AGENTS.md` files. Load this file before you write or revise such text. This file holds the four
admission criteria and the delegation rule for repo rule text, in its section Admission Criteria for New Prompts and
Rules.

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
- Use commas, colons, parentheses, or sentence restructuring for clauses, keeping prose free of dashes.
- Name things with plain words and the established terms of the domain, so the reader knows each name
  directly.
- Give each concept one name, and use that name every time.
- Before you name a new concept, find the name that the existing text uses.
- Place rejected alternatives and contrasting examples on pages for the user alone; keep model-read rules
  and examples focused on the practice itself.
- When you replace a rejected alternative, keep its fact by naming the exact target or condition.
- Describe current system state by what the system does, stating an absent feature by what serves in its
  place.

## Admission Criteria for New Prompts and Rules

Delegate each change to repo rule text in `prompts/` or `skills/` of the charlie-bot checkout as
`charliebot delegate --task-type implement`. Every new or revised prompt or rule meets four conditions before
landing, and its Reviewer Checklist carries all four:

1. Real recurring need: name the recurring failure or user boundary that a capable model misses without
   this text.
2. Merge or replace in place: state a category-level invariant, fold into or replace an existing rule in
   place so total rule load stays bounded, and list every other file still stating the old rule so every copy
   updates together.
3. Narrowest surface and positive form: place the rule once at the command refusal, owning skill, or owning
   repository doc that meets the case (reserving shared prompts for rules every run needs), state the target
   outcome, safety boundary, or external contract as what to do (leaving execution steps, command pipelines,
   slot layouts, and phrasing templates to the agent), and keep deterministic checks in code or CLI
   assertions.
4. Cross-family trimming review: when another model family is configured, have a reviewer from a different
   model family confirm that a capable model would miss the requirement if the new lines were removed.

Host rule files under `$CHARLIEBOT_HOME` follow Direct Work in `prompts/master.md`: a small edit goes in directly, and
a larger one goes to a repo-less worker.

These rules are the single style reference for new text; text that predates them takes them at its next edit.
