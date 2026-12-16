---
name: linear
description: This skill should be used when the user asks to read, create, update, or search Linear issues, projects, cycles, or teams.
version: 1.2.0
---

# Linear

Read, create, update, and search issues in Linear using the Linear GraphQL API.

## Configuration

- API endpoint: `https://api.linear.app/graphql`
- Key: a Personal API Key, which the operator stores in the profile home's `credentials.yaml` under `linear.api_key`.
- Send every Linear request through `charliebot linear request`, including a request that a script builds: the script runs that command and does not call the GraphQL endpoint with its own HTTP client. The command is the one reader of the key, so the key stays out of session commands, output and run records.

## API Reference

`charliebot linear request` sends one GraphQL request and prints Linear's JSON response. It reads the body from stdin, or from the file that `--file <path>` names. The body is a JSON object with a string `query` and an optional `variables` object.

```sh
charliebot linear request <<'JSON'
{"query":"query { viewer { id name email } }"}
JSON
```

| Exit code | Meaning |
|---|---|
| 0 | HTTP 200 and a JSON response without an `errors` key. |
| 1 | Another status, an `errors` key, invalid response JSON or a network failure. |
| 2 | Invalid arguments or request body. |
| 3 | The credentials file cannot be read or `linear.api_key` is missing. |

Pipe the output to `jq` to format it.

### Operations

| Need | Operation |
|---|---|
| Who am I | `viewer { id name email }` |
| Teams | `teams { nodes { id name key } }` |
| List issues | `issues(filter: $filter, first: 50)` with nested filters, such as `{"team":{"key":{"eq":"TEAM_KEY"}}}`, `{"assignee":{"name":{"eq":"Name"}}}`, or `{"state":{"name":{"in":["Todo","In Progress"]}}}` |
| One issue | `issue(id:)`, which accepts a UUID or a human identifier such as `ENG-123`; select `comments { nodes { body user { name } createdAt } }` for comments |
| Semantic search | `searchIssues(term:, first: 20)` |
| Structured search | `issues(filter:{or:[{title:{containsIgnoreCase:K}},{description:{containsIgnoreCase:K}}]})` |
| Create issue | `issueCreate(input: IssueCreateInput!)` with `teamId`, `title`, `description` (Markdown), `priority`, `assigneeId` |
| Update issue | `issueUpdate(id:, input:)` |
| Add comment | `commentCreate(input: {issueId, body})` |
| Projects | `projects(first: 50) { nodes { id name state { ... on ProjectState { name } } } }` |
| Cycles | `team(id:) { cycles(first: 10, orderBy: createdAt) { nodes { id name startsAt endsAt } } }` |

Priority: 0=No priority, 1=Urgent, 2=High, 3=Medium, 4=Low.

### Read a Whole Connection

Linear returns 50 items when `first` is omitted, and it documents no upper bound for `first`. Request
`pageInfo { hasNextPage endCursor }` in each connection. To read the whole result set, pass `pageInfo.endCursor` as
`after` on the next request with the same `filter`, and repeat while `hasNextPage` is true.

### Two-path recall

The two paths answer different questions, so run both and deduplicate before
presenting. The semantic path `searchIssues(term:)`
returns hits for unrelated terms, so it answers "does anything look like this"
but cannot prove that no matching issue exists. The structured path
`issues(filter:{or:[{title:{containsIgnoreCase:K}},{description:{containsIgnoreCase:K}}]})`
answers "does an issue containing K exist"; an empty result is a usable negative.
A conclusion of "no matching issue" requires the structured path; present the
deduplicated union of both paths.

### Archived issues

A mutation on an archived issue (one with a non-null `archivedAt`) fails with
`Entity not found: Issue`, `commentCreate` included, while queries still return
the issue. Before a write to an issue, read its `archivedAt`. When it is set,
unarchive (`issueUnarchive`), make the write, then archive it again
(`issueArchive`) so the issue ends in its original archive state.

## Rules

- **Subtree rules:** When subtree rules define a project's Linear language, record format, or authenticated CLI wrapper, follow those subtree rules inside that project.
- **Write language:** When the instance's host config sets the Linear write language, the Linear text you write follows it. `charliebot linear request` enforces that setting, and a subtree rule's `Linear-Language` directive overrides it inside that subtree.
- **Default assignee:** Use the host-configured default assignee if one is set (host-specific skill / MEMORY); otherwise leave unassigned and ask the user.
- **Issue writes:** Issue creation, updates, and comment posts proceed directly and are reported with the issue
  identifier and link; issue and comment deletion follows the deletion rule in External System Writes. The canonical
  rule is External System Writes in `~/workspace/charlie-bot/prompts/master.md`.
- **Deleted duplicate comments:** After deleting an agent's own Linear comment that another comment on the issue keeps,
  report the deleted comment's id and the issue's comment list read back after the deletion.
- **Feishu for documentation:** Create a Feishu document for a Linear issue when the user asks for one or when the issue's detail is meant for colleagues to read; otherwise the detail stays in the issue's session artifacts rather than in Linear comments or long descriptions. When a doc exists, each Linear issue maps to **one** Feishu document, subsequent updates append to the same Feishu doc never a new one, the Feishu doc title matches the Linear issue title, and the Feishu doc URL is linked in the Linear issue description.
- **Default Feishu doc sharing:** When creating the Feishu doc associated with a Linear issue, set its public permission following the policy in the Feishu skill (skills/feishu/SKILL.md). Any Feishu permission change for that doc, including the default `tenant_readable` setup, needs explicit user approval before the permission write is sent.

## Content conventions

- Issue body: goal and deliverables only. No status updates, no implementation
  detail, no results. When no Feishu doc exists, progress and technical content
  live in the issue's session artifacts; when one exists, they live in the linked
  Feishu doc.
- Externally shared Feishu result docs are written in the report language that the instance's own rules name,
  structured as:
  what was done, which optimizations, final results, experiment environment,
  reproducible scripts. No process narrative.
