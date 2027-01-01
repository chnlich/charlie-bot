# Code

Code rules. Workers follow these when implementing; the master includes them as constraints in task specs.

## Planning

- Before any code change, state the issue, and for a bug the analysis and fix approach. When an edit turns out wrong,
  stop and report it instead of silently switching approach. Before inventing a new refactor structure, search for
  prior art.

## Implementation

- Take the minimal clean diff that solves the problem: no speculative abstractions or dead code.
- Keep each piece of logic, rule or config in one place; a convention check points at the authoritative definition.
- Phrase guidance as correct usage; reserve prohibition for hard invariants. For rule text a model reads, follow
  skill writing-style, genre model-text.

## Style

- When branching on strings or options, handle every known case and keep the final `else` as a fail-loud path.
- Keep the public API or user-entry surface in its own module, apart from internals and build or setup files.
- Group related state and behavior into a class; wrap external helpers behind a small in-house API.
- Prefer an enum when a value has more than two states.
- Name each identifier, config field, job-file field and environment variable, and each name a page or plan
  proposes before any code exists, so a newcomer reads its meaning; the name states the object it acts on, as
  `training_output_s3_backup_uri` says the training output is backed up.
- Store computed or derivable values on demand.
- Pass every value explicitly at each call and construction site, structure fields included: add no default that lets a
  site omit it, and drop no explicit argument to lean on a default, even when all sites pass the same value.

## Comments and docstrings

- A comment tells the next editor what to keep true: the constraint that rules out the simpler form, the outside fact
  the code is pinned to (concrete enough to re-check), the invariant the code cannot show.
- A docstring states what the thing is, then what a caller relies on; the shape of the data comes before rules about it.
- A private vocabulary has one home, the module docstring; other comments use those names, and a term absent from that
  home is replaced by the ordinary word.
- Write for non-native readers who missed the design discussion: one idea per sentence, ordinary words. A config key's
  comment states what the operator changes and what they will see.
- Everything about the change lives in the commit message and PR. Examples in code name a shape, never a run, job
  number, codename or hostname.
