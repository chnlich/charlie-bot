---
name: feishu
description: This skill should be used when the user asks to read, create, or edit Feishu/Lark documents, search docs in their Feishu workspace, fetch content from a Feishu wiki or docx URL, read chat messages, or read the meeting notes that AI Notes Assistant sends (docx, wiki or Minutes link).
version: 2.2.0
---

# Feishu Docs

Read, create, and edit documents in the Feishu workspace through the Feishu Open API with a user access token.

**Report each write.** Feishu does not support online review/diff. Create and edit documents directly, and state in the
session reply or report what each write changed. A write that changes who can read a document follows Public Permission
below.

## Configuration

- Credentials location: `$CHARLIEBOT_HOME/credentials.yaml`, section `feishu`: `app_id`, `app_secret`,
  `user_access_token`, `refresh_token`.
- Auth method: OAuth2 user access token (acts as the user's own account); `charliebot feishu request` reads it inside
  its own process, so no token appears in a command, an output or a run record.

## API Reference

Send every request through `charliebot feishu request <METHOD> <URL>`, which calls only the hosts of its service
(open.feishu.cn, open.larksuite.com); its `--help` carries the body, header and response flags. It adds the bearer
header and prints the 2xx response body.

| Exit code | Meaning |
|---|---|
| 0 | A 2xx response whose `code` is absent or `0`. |
| 1 | Another status, a nonzero `code`, or a network failure. |
| 2 | Invalid arguments. |
| 3 | `credentials.yaml` is unreadable or a required `feishu` key is missing. |

### Read a Wiki or Docx Page

- Docx URL `https://xxx.feishu.cn/docx/{doc_token}`: `GET .../docx/v1/documents/{doc_token}/raw_content`; the plain text
  is in `data.content`.
- Wiki URL `https://xxx.feishu.cn/wiki/{node_token}`: resolve with `GET
  https://open.feishu.cn/open-apis/wiki/v2/spaces/get_node?token={node_token}`; `data.node.obj_token` is the document id
  and `data.node.obj_type` its type (usually `docx`). Then read the document as above.
- For block types (headings, code, tables): `GET .../docx/v1/documents/{doc_token}/blocks?page_size=500`, following
  `page_token` for pagination.

### Search Documents

`POST https://open.feishu.cn/open-apis/suite/docs-api/search/object` with `search_key`, `count` and `docs_types`. It
needs the `search:docs:read` user scope. Results are in `data.docs_entities[]`, each with `docs_token`, `docs_type`, and
`title`.

- When `docs_types` contains `"doc"`, search returns an empty result. Search has poor recall for every document type.
- Treat an empty result as inconclusive, and verify an absence claim with another search surface or a known document
  link.
- Search returns only notes the user owns or the owner shared with the user. Meeting notes match the title prefixes
  `智能纪要：` or `AI notes: `, and transcripts match `文字记录：` or `Meeting transcript: `.

### Chat Messages and Meeting Notes

Read meeting notes when the user asks for the latest notes, when a task names a meeting, and when a task rests on what
people said, decided or did together. There is no scheduled reading. Every call is a read sent through `charliebot feishu
request` as the user.

**Partly verified:** message search (`search/v2/message`) answers live. The chat-list and message calls come from
Feishu's API docs and stay unverified: a live chat-list read failed with `232025 Bot ability is not activated`, the
bot-capability prerequisite the docs name, before any scope check.

- The AI Notes Assistant's message is found through message search (`POST
  https://open.feishu.cn/open-apis/search/v2/message`, scope `search:message`, returning message ids), the chat list
  (`GET .../im/v1/chats`, scope `im:chat:readonly`, group chats only), or one chat's message list (`GET
  .../im/v1/messages?container_id_type=chat&container_id=<chat_id>`, scopes `im:message:readonly` and
  `im:message.p2p_msg:get_as_user` or `im:message.group_msg:get_as_user`).
- `GET .../im/v1/messages/<message_id>` (same scopes) fetches one message; `data.items[0].body.content` is a JSON
  string whose shape depends on `msg_type`.
- The notes link in that content is a docx URL `https://<tenant>.feishu.cn/docx/<doc_token>` (read it as above), a wiki
  URL `https://<tenant>.feishu.cn/wiki/<node_token>` (resolve it, then read a `docx` target), or a Minutes URL
  `https://<tenant>.feishu.cn/minutes/<minute_token>` (the token is the last path segment, 24 characters).
- A Minutes link is not readable with the current scopes. Report the link to the user and name the two scopes that would
  make it readable, `minutes:minutes:readonly` and `minutes:minutes.transcript:export`; the user decides whether to add
  them to the OAuth2 scope list.
- A notes document that the user cannot see fails on permission, not on scope. Ask the user for access instead of
  retrying. When the notes of a meeting that another person owns are not visible, ask the user for the notes link.

### A New Group Message as the Bot

`charliebot feishu reply --chat <oc_chat_id> --file <path>` posts the text as a new message in that group's main chat,
sent by the bot, which must already be in the group. The session then listens to that message's thread alone, plain quote
replies to it included; later replies there take `--thread` with the readback's `message_id`.

### Public Permission

`GET` and `PATCH https://open.feishu.cn/open-apis/drive/v2/permissions/{token}/public?type=docx` inspect and set the
public-sharing policy of a docx document. A `PATCH` body sets `link_share_entity`. It needs the user scopes
`docs:permission.setting:read` and `docs:permission.setting:write_only`, and a `PATCH` is a write that needs explicit
user approval.

Default policy for Linear-linked docs:
- `link_share_entity: tenant_readable`, so the document is readable within the configured tenant.
- Do **not** widen to `tenant_editable` unless the user explicitly asks.
- Do **not** enable external public access by default.

### Create, Browse, and Edit

- Create: `POST https://open.feishu.cn/open-apis/docx/v1/documents` with `title` and an optional `folder_token`. The
  response has `data.document.document_id`. Without `folder_token`, the document lands in the user's root folder.
- Browse a wiki space: `GET https://open.feishu.cn/open-apis/wiki/v2/spaces/{space_id}/nodes?page_size=50`.
- Add blocks: `POST .../docx/v1/documents/{document_id}/blocks/{block_id}/children` with a `children` array. The
  top-level block's `block_id` equals `document_id`. Common block types: `2` text, `3`/`4`/`5` heading 1–3, `12` bullet,
  `13` ordered list, `14` code block, `31` table (two-step, below). `32` (table cell) is created automatically; never
  insert it.
- Tables: create block type `31` with `property.row_size` and `property.column_size`. The response's
  `data.children[0].table.cells` lists the cell block ids in row-major order. Fill each cell by adding a text block
  (type `2`) as its child. Limits: at most 5 table blocks per request, and 3 edits per second per document, so wait
  about 0.4 s between cell writes. Header-row styling is cosmetic in Feishu.
- Update a block: `PATCH .../docx/v1/documents/{document_id}/blocks/{block_id}` with `update_text_elements`.
- Delete blocks: `DELETE .../docx/v1/documents/{document_id}/blocks/{block_id}/children/batch_delete` with `start_index`
  and `end_index`.

## Token Refresh

The user access token expires every **2 hours**; `charliebot feishu request` refreshes it automatically on a `401` or an
expired-token code (`99991663` or `20005`) and retries once. Never mint, print or store a token by hand. If the refresh
fails, the command exits 1 and leaves `credentials.yaml` unchanged; when the refresh token's `refresh_token_expires_in`
lifetime ends, re-authorize as the OAuth2 Re-authorization section states.

## OAuth2 Re-authorization

A Feishu user token that expires or needs new scopes re-authorizes through a `login:<name>` watch on the Feishu user
login row of `/host-auth`, registered as Browser Login Watch in `prompts/task_base.md` states. A successful `user_info`
request then shows that the new token works:

```bash
charliebot feishu request GET https://open.feishu.cn/open-apis/authen/v1/user_info
```

The scope list below is the canonical record of the scopes the token keeps: each `consent-url` call names the complete
list, and a scope left out is not requested again. It holds every user scope that this skill's sections use; when a
section adds a scope, add it here. A scope that a section names only as a later addition stays out until the user
decides to add it.

```bash
charliebot feishu consent-url --scope search:docs:read docx:document wiki:wiki:readonly docs:permission.setting:read docs:permission.setting:write_only im:message:readonly im:message.p2p_msg:get_as_user im:message.group_msg:get_as_user im:chat:readonly search:message offline_access
```

- Each scope must be enabled for the app in the Feishu console before the authorization; otherwise it fails with error
  `20027`.
- `offline_access` is required to receive a `refresh_token`.
- Feishu does not report which scopes a user token holds, so the list above is the record of the scopes the token should
  keep.

## Linking with Linear

- **Title format and date zone:** follow the instance's own rules.
- **Organize by date:** a Feishu doc linked from a Linear issue is a living document. Structure it with **H1 date
  headers** (for example `# 2026-03-26`), one section per day. New updates append a new date section, and never
  overwrite a previous date.

## Content conventions

For docs linked to a Linear issue, the division of content between the issue and the doc is defined in the `linear`
skill (Content conventions).
