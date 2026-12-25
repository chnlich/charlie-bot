---
name: llm-context-guideline
description: Placement and admission policy for content that enters LLM context;
  its chapters currently govern the memory store (admission whitelist, the
  three proof questions, entry form and labeling, canon change rules,
  model-context phrasing, the proposal review and landing flow). Reload in
  full before touching memory content.
user-invocable: false
---

# Memory Curation Policy

Context is capability: the store carries the smallest set of entries that still changes future actions. A surface the
reader already reads unconditionally (a prompt, a skill, the owning repo's docs) wins over the store. This file governs
the daily curator and user-directed promotions alike.

The store (`$CHARLIEBOT_HOME/memory/`) is a local git repo with one durable fact or rule set per file under
`entries/<topic>/<slug>.md`, front matter limited to `scope`, `topic`, `audience`, `title`, and a markdown body.
Sessions only stage candidates (`charliebot memory add`, labeled at curation). The canon changes two ways: the daily
curation run lands its reviewed proposal, and a session commits a change the user approves.

## Phrasing for model context

Text that enters model context follows skill writing-style, genre model-text.

## Admission test

Admission is judged at curation time, with evidence, over staged candidates. The store admits three kinds of entry, and
only these:

1. A ruling or preference the user stated, when a capable model does not follow it by default. A wish that the user
   states in several requests is a standing wish: that the user names it in each request is evidence for the candidate
   and never by itself a reason to reject it.
2. A mechanism or fact whose rediscovery would cost a real investigation and that still reads true a month from now.
3. A host, cluster, or account level pointer that cannot be guessed and has no owning document.

Everything else stays out, general engineering and statistical reasoning included; when in doubt, reject the candidate
and name it in the PR page. An entry records what holds across models, fixes and runs. Ephemeral identifiers and
incident telemetry stay in logs and `LESSONS.md`. Repository knowledge belongs in the owning repo's docs or skill, with
at most a pointer line in an entry, unless the exception in `## Commit message prefixes` applies. Project knowledge and
domain conventions belong with their project or domain, in its skill or its domain topic.

- Name the project work, the reader and the delivery path that the entry changes. A cluster or host fact enters only
  when it binds every project there; session-wide rules go in resident topics. When a natural home is blocked, fix the
  obstruction.
- Trim the entry before presenting it; name the home of a fact that trimming moves out, quoting the line there that
  states it or listing the edit that is still missing.

An admit or revise answers three proof questions, each heading one proof line in the PR page and its commit body; a
question that finds no answer rejects the candidate:

- **When will this be used again, and what will it change?**
- **Why is the store the cheapest home?**
- **Is this the most concise expression?**

A candidate's text is a claim. Before presenting its figures, verify them against the live system with read-only queries
that cause no side effect for any account. Exclude completion or inference calls, writes, and requests that the claim
predicts the system refuses. A revise re-verifies the surviving claims of the entry it edits with the same queries. When
no read-only query can check a claim, keep its text, and name the claim as unverified on the PR page, with the reason.

A trap claim about shared infrastructure enters only with its root cause named and reproduced outside the originating
session. A fixable obstruction is fixed instead of recorded.

Data cheap to re-obtain and measured figures stay in their canonical source (run dir, table, ticket, manifest); the
entry says where to look.

## Admission is merge-first and strict

The default action for a passing candidate is **merging into an existing entry**: a `revise` that extends the entry
whose theme already covers it, so `git diff` shows the before and after. Creating a **NEW** entry additionally requires
both:

a. **No theme coverage**: no existing entry's theme covers this candidate. Check the index (`charliebot memory query
   --index`) before proposing one.
b. **Title-honesty**: the title honestly describes the entry's whole content after the change. A title that over- or
   under-states the body is a reject reason.

## The skills boundary

The store holds decision knowledge: facts, rules, and conventions that change what the reader does next. Step-by-step
operating procedures (command sequences, recipes, and their reference files) live in the owning skill. A
procedure-shaped candidate is rejected once its owning skill states it, with that line quoted; until then it stays in
staging with the missing edit listed. Live state under active investigation stays with its owning system. One home per
item: when a rule is admitted to the store, the store entry replaces the skill's copy of it.

## Labeling: the three axes plus title

Every entry carries `scope`, `topic`, `audience`, and `title` in its front matter:

- **scope** in `user` | `host`: `user` follows the human across machines. `host` is tied to this machine (hostnames,
  local paths, hardware, internal endpoints).
- **topic**: one entry has exactly one topic, equal to its `entries/<topic>/` directory and present in the `topics`
  vocabulary, which grows only by user ruling. Cross-topic content belongs in a resident topic (`workflow`, `rulings`).
  The ` resident` suffix in `topics` marks topics whose entries inject in full at master spawn. A query returns the
  whole topic, audience-filtered; agents see topics only, so the topic is the sole retrieval unit.
- **audience**: a comma list of `master` | `worker`, at least one, naming who receives the entry's full body at spawn. A
  master spawn gets master-audience entries in resident topics as full text and no index of the other entries. A worker
  spawn gets worker-audience entries matching the repo basename as full text and every other entry as an index line.
  Both roles: `audience: master, worker`.
- **title**: one non-empty line honestly describing the whole entry. Index lines and spawn-injected headings display it.

## Entry form

State each fact once, in English and in timeless form, with code, paths, identifiers and commands verbatim; dates,
session ids, commit hashes, quoted rulings, event history and attribution labels (`（用户定）`, `（用户裁定）`) stay out.
Follow skill writing-style, genre model-text, and apply the admission test to each line and to the whole entry,
which runs as long as its durable facts require. When a ruling's exceptions reveal its criterion, state the
criterion; ask the user when none can be recovered. `charliebot memory proposal commit` enforces 120 display columns
per line.

Machines go by hostname. When context changes, revise the entry in place. A retired system's content leaves the store
entirely.

## Commit message prefixes

Curation commits use one of four prefixes, so `git log` enumerates the canon's history:

- `admit: <topic>/<slug> (<title>)`: a new entry promoted from staging.
- `revise: <topic>/<slug> (<title>)`: an in-place edit of an existing entry, including merge-ins of change-proposing
  captures.
- `remove: <topic>/<slug> (<title>)`: an entry's removal from the store.
- `scaffold: <description>`: a `topics` vocabulary change, adding or retiring a topic.

A commit body carries the entry's three proof lines, each headed by the question it answers, plus one `Staging: <file>`
line per staging candidate the commit consumed.

An `admit:` or `revise:` commit on an entry whose topic names a workspace repository needs a `Why-not-repo: <reason>`
line in its body. A workspace repository is a git repository directly under a `paths.workspace_dirs` directory, matched
by name case-insensitively. The reason states why the owning repository cannot hold it, for example a host-local
toolchain pin, a personal approval boundary, or a private host or cluster binding that a shared or public repository
cannot carry. `charliebot memory proposal commit` refuses the commit when the line is missing or its reason is a
placeholder. A `remove:` commit, and an entry on any other topic, needs no such line.

## Proposal review and landing

The day's curation reaches the user as one pull request: the `proposal` branch of the memory repo, drafted in the git
worktree `$CHARLIEBOT_HOME/memory-proposal/`. `charliebot memory proposal open` creates or realigns it with the live
base. Each entry or `topics` edit commits on the proposal branch with `charliebot memory proposal commit
--message-file <file> <path>`; `charliebot memory proposal land <sha>` then fast-forwards the live store to exactly
the reviewed head after its tree passes the store lint.

The PR page lists every PR commit with its proof lines, the reviewer's rewrites of the day, the conflicts between new
candidates and existing PR lines, and the candidates rejected since the PR opened.

The user reviews each landed range through its diff page and the PR page. A reply that reports a curation run gives
the diff page as an absolute markdown link, `[diff](<base_url><diff_path>&session=<curator session id>)`, beside the PR
page link; resolve `<base_url>` as the file-server skill states, and keep the `session` parameter, which routes
diff-page comments to the curator session. A reply that reports a refusal names the refusal's cause in plain words, and
the PR page's folded block holds the refusal verbatim.

A diff-page comment on a landed range is a user-directed fix: a delegated worker edits only the commented lines and
commits them to the live store's base branch, so the fix stays on the lines the user commented on. When a fix or a
prose-check rewrite changes lines that the PR added, commit it with `--replace-pr-lines`. Each user comment on a
landed range is evidence of a rule gap: after applying the comment, check whether the rules above would have kept the
commented content out of the store on their own; a revealed gap gets its one-line amendment in the same reply, landed
through the normal repo change flow, and the report names the amendment. A change the user approves inside a session
commits directly to the live store's base branch, and the next `open` rebases the PR onto it.

Write memory snapshots to `/tmp/charliebot-memory-bak/`, flat with their original filenames. Overwriting an earlier
snapshot is allowed. Keep backups outside `$CHARLIEBOT_HOME/`, including its session directories.
