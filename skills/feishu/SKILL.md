---
name: feishu
description: This skill should be used when the user asks to read, create, or edit Feishu/Lark documents, search docs in their Feishu workspace, fetch content from a Feishu wiki or docx URL, read chat messages, or read the meeting notes that AI Notes Assistant sends (docx, wiki or Minutes link).
version: 2.1.0
---

# Feishu Docs

Read, create, and edit documents in the Feishu workspace using the Feishu Open API with a user access token.

**IMPORTANT: User approval required for all writes.** Feishu does not support online review/diff. Before creating or editing any document, you MUST show the user the planned content and get explicit approval first.

## Configuration

- Credentials location: `$CHARLIEBOT_HOME/credentials.yaml`
- Keys (section `feishu`): `app_id`, `app_secret`, `user_access_token`, `refresh_token`
- Auth method: OAuth2 user access token (acts as the user's own account)
- Requests: send every Feishu Open API request through `charliebot feishu request`. The command reads the token from `credentials.yaml` inside its own process, so no token appears in a command, an output or a run record.

## API Reference

Send every request through `charliebot feishu request <METHOD> <URL>`:

```bash
charliebot feishu request GET 'https://open.feishu.cn/open-apis/docx/v1/documents/{doc_token}/raw_content'
charliebot feishu request POST 'https://open.feishu.cn/open-apis/suite/docs-api/search/object' \
  --json '{"search_key":"query","count":10,"docs_types":["docx","wiki"]}'
```

The command adds the bearer header itself and prints the 2xx response body. Pass a request body from a file with `--data-file <path>`, and add any other header with `--header 'NAME:VALUE'`.

| Exit code | Meaning |
|---|---|
| 0 | A 2xx response whose `code` is absent or `0`. |
| 1 | Another status, a nonzero `code`, or a network failure. |
| 2 | Invalid arguments. |
| 3 | `credentials.yaml` is unreadable or a required `feishu` key is missing. |

Pipe the response body to `jq` when you need one field.

### Read a Wiki Page

Wiki URLs look like: `https://xxx.feishu.cn/wiki/{node_token}`

**Step 1** — Resolve the wiki node to get the actual document token:
```
GET https://open.feishu.cn/open-apis/wiki/v2/spaces/get_node?token={node_token}
```
The response contains `data.node.obj_token` (the document ID) and `data.node.obj_type` (usually `docx`).

**Step 2** — Fetch document content:
```
GET https://open.feishu.cn/open-apis/docx/v1/documents/{obj_token}/raw_content
```
Returns plain text in `data.content`.

### Read a Docx Page

Docx URLs look like: `https://xxx.feishu.cn/docx/{doc_token}`

```
GET https://open.feishu.cn/open-apis/docx/v1/documents/{doc_token}/raw_content
```

### Get Document Blocks (Structured)

For richer content with block types (headings, code, tables, etc.):
```
GET https://open.feishu.cn/open-apis/docx/v1/documents/{doc_token}/blocks?page_size=500
```
Returns block tree in `data.items`. Use `page_token` from response for pagination.

### Search Documents

```
POST https://open.feishu.cn/open-apis/suite/docs-api/search/object
Content-Type: application/json

{
  "search_key": "your query",
  "count": 10,
  "docs_types": ["docx", "wiki"]
}
```

Requires the `search:docs:read` user scope. Results are returned in `data.docs_entities[]`, each with `docs_token`, `docs_type`, and `title`.

When `docs_types` contains `"doc"`, search returns an empty result. Search has poor recall for every document type.

- Treat an empty result as inconclusive.
- Verify an absence claim with another search surface or a known document link.

After a recorded meeting, Feishu stores AI notes and the transcript in the meeting owner's space. Search can match these title prefixes: notes titled `智能纪要：<title>` or `AI notes: <title>`, and transcripts titled `文字记录：<title>` or `Meeting transcript: <title>`.

- Search returns only notes the user owns or the owner shared with the user.
- When the notes of a meeting that another person owns are not visible, ask the user for the notes link.

### Read Chat Messages and Meeting Notes (on demand)

Use this only when the user asks to read the latest meeting notes or names a meeting in a task. It is a read path: no call in it sends a message, adds a member or changes a chat. Send each call through `charliebot feishu request` as the user.

**Unverified:** the chat and Minutes calls are written from Feishu's API docs and stay unverified until a live read passes. Until the scopes in OAuth2 Re-authorization are granted they fail with `99991679`. Feishu's docs also list bot capability as a prerequisite of the chat message list and get calls.

**Find the message.** Any one of these reads finds it. The AI Notes Assistant message sits in the user's single chat with that bot:
- Message search: `POST https://open.feishu.cn/open-apis/search/v2/message`, body `query` (a keyword such as the meeting title or 智能纪要), optionally `chat_type` (`p2p_chat` or `group_chat`) and `start_time` / `end_time`. Scope `search:message`. Returns `data.items` (message ids), `has_more` and `page_token`. It covers only messages the user can see.
- Chat list: `GET https://open.feishu.cn/open-apis/im/v1/chats`. Scope `im:chat:readonly`. It lists group chats only; single chats never appear in it.
- Message list in one chat: `GET https://open.feishu.cn/open-apis/im/v1/messages?container_id_type=chat&container_id=<chat_id>`. Scope `im:message:readonly`, plus `im:message.p2p_msg:get_as_user` for a single chat or `im:message.group_msg:get_as_user` for a group chat.
- Get one message: `GET https://open.feishu.cn/open-apis/im/v1/messages/<message_id>`. Same scopes as the message list. The message is at `data.items[0]`, with `chat_id`, `msg_type` and `body.content`.

Search returns ids only, so fetch each id with the get call to read its content.

**Extract the notes link.** `body.content` is a JSON string whose shape depends on `msg_type`. Search the whole string for these link forms, because a card or post nests the link inside its structure:
- `https://<tenant>.feishu.cn/docx/<doc_token>`: a notes document.
- `https://<tenant>.feishu.cn/wiki/<node_token>`: resolve it as in Read a Wiki Page, then read the document it points to when `obj_type` is `docx`.
- `https://<tenant>.feishu.cn/minutes/<minute_token>`: a Minutes recording. `minute_token` is the last path segment, 24 characters long.

**Read the linked notes.**
- docx: `GET https://open.feishu.cn/open-apis/docx/v1/documents/<doc_token>/raw_content`. Scope `docx:document`; this read already works with the current token.
- Minutes: `GET https://open.feishu.cn/open-apis/minutes/v1/minutes/<minute_token>` for the title, owner, duration and url. Scope `minutes:minutes:readonly`. Then `GET https://open.feishu.cn/open-apis/minutes/v1/minutes/<minute_token>/transcript` for the text. Scope `minutes:minutes.transcript:export`. Optional query `need_speaker`, `need_timestamp` and `file_format`. The transcript endpoint returns a file stream, not JSON. Error `2091003` means transcription is not finished yet; `2091005` means the user cannot read that minute.

A notes document or minute that the user cannot see fails on permission, not on scope. Ask the user for access instead of retrying.

### Public Permission

Use this to inspect or update the public-sharing policy for a docx document:

```
GET https://open.feishu.cn/open-apis/drive/v2/permissions/{token}/public?type=docx
PATCH https://open.feishu.cn/open-apis/drive/v2/permissions/{token}/public?type=docx
Content-Type: application/json

{
  "link_share_entity": "tenant_readable"
}
```

Use the doc token / `document_id` as `{token}`.

Required user scopes:
- `docs:permission.setting:read`
- `docs:permission.setting:write_only`

`PATCH` is a write and still requires explicit user approval before execution.

Default policy for Linear-linked docs:
- `link_share_entity: tenant_readable` so the document is readable within the configured tenant
- Do **not** widen to `tenant_editable` unless the user explicitly asks
- Do **not** enable external public access by default

### List Wiki Space Nodes

To browse a wiki space:
```
GET https://open.feishu.cn/open-apis/wiki/v2/spaces/{space_id}/nodes?page_size=50
```

### Create a Document

```
POST https://open.feishu.cn/open-apis/docx/v1/documents
Content-Type: application/json

{
  "title": "Document Title",
  "folder_token": "optional_folder_token"
}
```
Returns `data.document.document_id`.

To create in a specific folder, provide `folder_token`. Omit it to create in the user's root folder.

### Add Content Blocks to a Document

```
POST https://open.feishu.cn/open-apis/docx/v1/documents/{document_id}/blocks/{block_id}/children
Content-Type: application/json

{
  "children": [
    {
      "block_type": 2,
      "text": {
        "elements": [
          {
            "text_run": {
              "content": "Your text here",
              "text_element_style": {}
            }
          }
        ]
      }
    }
  ]
}
```

Common block types:
- `2` — Text paragraph
- `3` — Heading 1
- `4` — Heading 2
- `5` — Heading 3
- `12` — Bullet (unordered list)
- `13` — Ordered list
- `14` — Code block
- `31` — Table (use two-step process below)
- `32` — Table cell (auto-created, do not insert manually)

For the top-level document block, `block_id` equals `document_id`.

### Insert a Table

Tables require a two-step process: create the table block, then fill each cell.

**Step 1** — Create the table (block_type 31):
```
POST https://open.feishu.cn/open-apis/docx/v1/documents/{document_id}/blocks/{block_id}/children

{
  "children": [
    {
      "block_type": 31,
      "table": {
        "property": {
          "row_size": 3,
          "column_size": 2
        }
      }
    }
  ]
}
```

The response contains `data.children[0].table.cells` — a flat array of cell block IDs in **row-major order** (row0col0, row0col1, row1col0, row1col1, ...).

**Step 2** — Fill each cell by adding a text block as its child:
```
POST https://open.feishu.cn/open-apis/docx/v1/documents/{document_id}/blocks/{cell_block_id}/children

{
  "children": [
    {
      "block_type": 2,
      "text": {
        "elements": [
          {
            "text_run": {
              "content": "Cell content",
              "text_element_style": {}
            }
          }
        ]
      }
    }
  ]
}
```

**Important notes:**
- Max 5 table blocks per request
- Rate limit: 3 edits/sec per document — add ~0.4s delay between cell writes
- Header row styling is cosmetic in Feishu — first row has no special API treatment

### Update a Block

```
PATCH https://open.feishu.cn/open-apis/docx/v1/documents/{document_id}/blocks/{block_id}
Content-Type: application/json

{
  "update_text_elements": {
    "elements": [
      {
        "text_run": {
          "content": "Updated text"
        }
      }
    ]
  }
}
```

### Delete Blocks

```
DELETE https://open.feishu.cn/open-apis/docx/v1/documents/{document_id}/blocks/{block_id}/children/batch_delete
Content-Type: application/json

{
  "start_index": 0,
  "end_index": 1
}
```

## Token Refresh

The user access token expires every **2 hours**. `charliebot feishu request` handles this itself: when Feishu answers `401` or an expired-token code (`99991663` or `20005`), the command gets an app access token from `app_id` and `app_secret`, exchanges the stored `refresh_token`, writes the new `user_access_token` and `refresh_token` to `credentials.yaml`, and retries the request once. Never mint, print or store a token by hand.

If the refresh itself fails, the command exits 1 and leaves `credentials.yaml` unchanged.

The refresh token's lifetime is the `refresh_token_expires_in` value in the token response; it is not a fixed period. If it expires, ask the user to re-authorize via OAuth.

## OAuth2 Re-authorization

When the refresh token expires or new scopes are needed, the user must re-authorize. Request the complete scope list below in one `consent-url` call. A re-consent lists every scope the token keeps, and a scope left out of the call is not requested again. The list is every user scope that this skill's sections name; when a section adds a scope, add it here.

```bash
charliebot feishu consent-url --scope search:docs:read docx:document wiki:wiki:readonly docs:permission.setting:read docs:permission.setting:write_only im:message:readonly im:message.p2p_msg:get_as_user im:message.group_msg:get_as_user im:chat:readonly search:message minutes:minutes:readonly minutes:minutes.transcript:export offline_access
```

1. Print the authorize URL with `consent-url` and open it in a browser. The URL carries the app id and redirects to `http://localhost:9999/callback`.
2. User authorizes and gets redirected to `http://localhost:9999/callback?code=XXX`.
3. Exchange the code: `charliebot feishu exchange-code XXX`. The command gets an app access token from `app_id` and `app_secret` and stores the new `user_access_token` and `refresh_token` in the `feishu` section of `credentials.yaml`. It prints no token.
4. Confirm with a request, for example `charliebot feishu request GET https://open.feishu.cn/open-apis/authen/v1/user_info`.

- Each scope must be enabled for the app in the Feishu console before the authorization; otherwise it fails with error `20027`.
- `offline_access` is required to receive a `refresh_token`. Without it the user access token cannot be refreshed after it expires.
- Feishu does not report which scopes a user token holds, so this command's list is the record of the scopes the token should keep.

## URL Parsing

Extract tokens from Feishu URLs:
- `https://<tenant>.feishu.cn/wiki/WIKINODETOKENEXAMPLE0123` → node_token = `WIKINODETOKENEXAMPLE0123` (wiki, needs 2-step)
- `https://<tenant>.feishu.cn/docx/DOCTOKENEXAMPLE0123` → doc_token = `DOCTOKENEXAMPLE0123` (direct read)
- `https://<tenant>.feishu.cn/minutes/<minute_token>` → minute_token = the last path segment, 24 characters (Minutes, see Read Chat Messages and Meeting Notes)

## Linking with Linear

- **Title format:** `{identifier} {title}` — e.g. `ABC-123 Example Linear issue title`
- **Organize by date:** Feishu docs linked from Linear issues are living documents with ongoing updates. Structure content with **H1 date headers** (e.g. `# 2026-03-26`) as top-level sections. Each day's work goes under its date. New updates append a new date section — never overwrite previous dates.
- **Use Pacific Time (PT) for dates** — all date headers use `America/Los_Angeles` timezone, not UTC. Run `TZ=America/Los_Angeles date +%Y-%m-%d` to get the correct date.

## Content conventions

For docs linked to a Linear issue, the division of content between the issue and
the doc is defined in the `linear` skill (Content conventions).
