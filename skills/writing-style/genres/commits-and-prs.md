# Commits and PRs

Style for commit messages and pull request descriptions.

## Order

- Commit messages convey why the change exists, how it works, and the evidence.
- PR descriptions convey why, how the changed system runs, the evidence, and how the diff reads.
- Organize both so a reviewer can find that information quickly.

## Why

- Open with the problem that the change removes, stated as its cost to the reviewer.
- Keep the summary line on the effect. Put the mechanism in the body.
- Say what the reviewer loses by skipping the change.

## How it works

- Describe how the changed system runs, in run order, before and after the change.
- Keep the section to one short paragraph.

## Evidence

- Quantify the problem and the improvement.
- For each number, name its source, so that the reviewer can rerun it.
- When a failing case exists, give it in full:
  - the input that triggers it
  - the observed cost
  - how often it occurs
- Name the past pattern that the change closes, so that the reviewer can recognize the next instance.
- Mark each unverified claim, and name the gate that settles it.

## How the diff reads

- Describe the approach in the order that the diff reads.
- Give each choice that is not obvious its reason in one clause.
- Say which parts change behavior and which parts only move code.

## Length and vocabulary

- The reviewer reads the description once, before the diff. Fit the description on one screen.
- Put a derivation, a glossary, or an operating guide in the code or the docs. Point to it from the description.
- Use the reviewer's terms.
- When the PR coins a term, define it in the docstring of the module that owns the term.
- Name that docstring before the description uses the term.
- Name a run by its measurement and its rerun command. Run identifiers, codenames, and hostnames resolve only
  for their author, and they date the text.

## Generator trailers

In a commit message or PR description, `Generated with ...` lines, and `Co-Authored-By ...` lines that name an
agent, model or bot, are backend-owned notices, not CharlieBot provenance. Write them only when the backend's own
instructions require them, in exactly the form those instructions give. Do not copy a form from git history. Never
read a backend option, pool, pool member, or model from them. A task spec must not require one backend's
generator-trailer form unless the delegation pins that backend and the required form is that backend's own form.
Without that pin, the spec either names no trailer requirement or requires only the writer's own
backend-required form.

Their presence, absence, or wording is not a review defect by itself. No commit or fix round rewrites a message
only to change them. The run record is the evidence for a run's backend and model. Already landed history stays
unchanged.
