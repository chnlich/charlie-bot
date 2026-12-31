---
name: linear
description: This skill should be used when the user asks to read, create, update, or search Linear issues, projects, cycles, or teams.
version: 1.3.0
---

# Linear

Read, create, update, and search issues in Linear using the Linear GraphQL API.

## Configuration

- API endpoint: `https://api.linear.app/graphql`
- Key: a Personal API Key, which the operator stores in the profile home's `credentials.yaml` under `linear.api_key`.
- Send every Linear request through `charliebot linear request` or `charliebot linear read`, including one a script
  builds: the script runs that command and does not call the GraphQL endpoint with its own HTTP client. The `linear` command is the one reader of the key, so
  the key stays out of session commands, output and run records.

## API Reference

`charliebot linear request` reads one JSON body (`query`, optional `variables`) from stdin or `--file <path>` and
prints the response. Exit codes: 0 for HTTP 200 without `errors`; 1 for another status, `errors` or a network failure;
2 for invalid input; 3 for a missing `linear.api_key`.

For a read that needs no variables, `charliebot linear read '<GraphQL query>'` takes the document as its one argument,
with the same exit codes, and refuses any operation that is not a query.

- A connection returns 50 items by default: follow `pageInfo.endCursor` to read a whole result set.
- `searchIssues(term:)` cannot prove absence: conclude "no matching issue" only from an empty structured
  `issues(filter:)`
  result, and run both paths when searching.

### Archived issues

A mutation on an archived issue (one with a non-null `archivedAt`) fails with `Entity not found: Issue`, `commentCreate`
included, while queries still return the issue. Before a write to an issue, read its `archivedAt`. When it is set,
unarchive (`issueUnarchive`), make the write, then archive it again (`issueArchive`) so the issue ends in its original
archive state.

## Rules

- **Subtree rules:** When subtree rules define a project's Linear language, record format, or authenticated CLI wrapper,
  follow those subtree rules inside that project.
- **Write language:** When the instance's host config sets the Linear write language, the Linear text you write follows
  it. `charliebot linear request` enforces that setting, and a subtree rule's `Linear-Language` directive overrides it
  inside that subtree.
- **Default assignee:** Use the host-configured default assignee if one is set (host-specific skill / MEMORY); otherwise
  leave unassigned and ask the user.
- **Issue writes:** Issue creation, updates, and comment posts proceed directly and are reported with the issue
  identifier and link; the write and deletion rules are External System Writes in
  `prompts/master.md`.
- **Deleted duplicate comments:** After deleting an agent's own Linear comment that another comment on the issue keeps,
  report the deleted comment's id and the issue's comment list read back after the deletion.
- **Feishu for documentation:** Create a Feishu document for a Linear issue when the user asks for one or when the
  issue's detail is meant for colleagues to read; otherwise the detail stays in the issue's session artifacts, not
  Linear comments or long descriptions. A doc maps one-to-one with its issue: updates append to the same doc, the doc
  title matches the issue title, and the doc URL is linked in the issue description.
- **Default Feishu doc sharing:** When creating the Feishu doc associated with a Linear issue, set its public permission
  following the policy in skill feishu. Any Feishu permission change for that doc,
  including the default `tenant_readable` setup, needs explicit user approval before the permission write is sent.

## Content conventions

- Issue body: goal and deliverables only. No status updates, no implementation detail, no results. Progress and
  technical content live in the issue's session artifacts, or in the linked Feishu doc when one exists.
- Externally shared Feishu result docs are written in the report language that the instance's own rules name, structured
  as: what was done, which optimizations, final results, experiment environment, reproducible scripts. No process
  narrative.
