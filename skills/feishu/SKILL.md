---
name: feishu
description: This skill should be used when the user asks to read, create, or edit Feishu/Lark documents, search docs in their Feishu workspace, fetch content from a Feishu wiki or docx URL, read chat messages, or read the meeting notes that AI Notes Assistant sends (docx, wiki or Minutes link).
version: 2.1.0
---

# Feishu Docs

Read, create, and edit documents in the Feishu workspace using the Feishu Open API with a user access token.

**Report each write.** Feishu does not support online review/diff. Create and edit documents directly, and state in the
session reply or report what each write changed and how to undo it. A write that changes who can read a document follows
Public Permission below.

## Configuration

- Credentials location: `$CHARLIEBOT_HOME/credentials.yaml`
- Keys (section `feishu`): `app_id`, `app_secret`, `user_access_token`, `refresh_token`
- Auth method: OAuth2 user access token (acts as the user's own account)
- Send every Feishu Open API request through `charliebot feishu request`. The command reads the token from `credentials.yaml` inside its own process, so no token appears in a command, an output or a run record.

## API Reference

Send every request through `charliebot feishu request <METHOD> <URL>`. It adds the bearer header and prints the 2xx
response body. Pass a request body with `--json '<body>'` or `--data-file <path>`, and add another header with
`--header 'NAME:VALUE'`. Pipe the body to `jq` when you need one field.

```bash
charliebot feishu request GET 'https://open.feishu.cn/open-apis/docx/v1/documents/{doc_token}/raw_content'
charliebot feishu request POST 'https://open.feishu.cn/open-apis/suite/docs-api/search/object' \
  --json '{"search_key":"query","count":10,"docs_types":["docx","wiki"]}'
```

| Exit code | Meaning |
|---|---|
| 0 | A 2xx response whose `code` is absent or `0`. |
| 1 | Another status, a nonzero `code`, or a network failure. |
| 2 | Invalid arguments. |
| 3 | `credentials.yaml` is unreadable or a required `feishu` key is missing. |

### Read a Wiki or Docx Page

- Docx URL `https://xxx.feishu.cn/docx/{doc_token}`: read `GET .../docx/v1/documents/{doc_token}/raw_content`. The plain text is in `data.content`.
- Wiki URL `https://xxx.feishu.cn/wiki/{node_token}`: resolve the node with `GET https://open.feishu.cn/open-apis/wiki/v2/spaces/get_node?token={node_token}`. Its `data.node.obj_token` is the document id and `data.node.obj_type` its type (usually `docx`). Then read the document as above.
- For block types (headings, code, tables), use `GET .../docx/v1/documents/{doc_token}/blocks?page_size=500` and follow `page_token` for pagination.

### Search Documents

`POST https://open.feishu.cn/open-apis/suite/docs-api/search/object` with `search_key`, `count` and `docs_types`. It needs
the `search:docs:read` user scope. Results are in `data.docs_entities[]`, each with `docs_token`, `docs_type`, and `title`.

- When `docs_types` contains `"doc"`, search returns an empty result. Search has poor recall for every document type.
- Treat an empty result as inconclusive, and verify an absence claim with another search surface or a known document link.
- Search returns only notes the user owns or the owner shared with the user. Meeting notes match the title prefixes
  `智能纪要：` or `AI notes: `, and transcripts match `文字记录：` or `Meeting transcript: `.

### Read Chat Messages and Meeting Notes (on demand)

Use this only when the user asks to read the latest meeting notes or names a meeting in a task. Every call is a read,
sent through `charliebot feishu request` as the user.

**Unverified:** the chat calls come from Feishu's API docs and stay unverified until a live read passes. Until the scopes in OAuth2 Re-authorization are granted, they fail with `99991679`. Feishu also lists bot capability as a prerequisite of the chat message list and get calls.

- Find the AI Notes Assistant message with message search (`POST https://open.feishu.cn/open-apis/search/v2/message`, scope `search:message`, returning message ids), the chat list (`GET .../im/v1/chats`, scope `im:chat:readonly`, group chats only), or the message list of one chat (`GET .../im/v1/messages?container_id_type=chat&container_id=<chat_id>`, scopes `im:message:readonly` and `im:message.p2p_msg:get_as_user` or `im:message.group_msg:get_as_user`).
- Fetch each message id with `GET .../im/v1/messages/<message_id>` (same scopes). Its `data.items[0].body.content` is a JSON string whose shape depends on `msg_type`.
- Search the whole content string for the notes link forms: `https://<tenant>.feishu.cn/docx/<doc_token>` (read it as above), `https://<tenant>.feishu.cn/wiki/<node_token>` (resolve it, then read a `docx` target), and `https://<tenant>.feishu.cn/minutes/<minute_token>`.
- A Minutes link is not readable with the current scopes. Report the link to the user and name the two scopes that would make it readable, `minutes:minutes:readonly` and `minutes:minutes.transcript:export`. The user decides whether to add them to the OAuth2 scope list.
- A notes document that the user cannot see fails on permission, not on scope. Ask the user for access instead of retrying. When the notes of a meeting that another person owns are not visible, ask the user for the notes link.

### Public Permission

`GET` and `PATCH https://open.feishu.cn/open-apis/drive/v2/permissions/{token}/public?type=docx` inspect and set the public-sharing policy of a docx document. A `PATCH` body sets `link_share_entity`. It needs the user scopes `docs:permission.setting:read` and `docs:permission.setting:write_only`, and a `PATCH` is a write that needs explicit user approval.

Default policy for Linear-linked docs:
- `link_share_entity: tenant_readable`, so the document is readable within the configured tenant.
- Do **not** widen to `tenant_editable` unless the user explicitly asks.
- Do **not** enable external public access by default.

### Create, Browse, and Edit

- Create: `POST https://open.feishu.cn/open-apis/docx/v1/documents` with `title` and an optional `folder_token`. The response has `data.document.document_id`. Without `folder_token`, the document lands in the user's root folder.
- Browse a wiki space: `GET https://open.feishu.cn/open-apis/wiki/v2/spaces/{space_id}/nodes?page_size=50`.
- Add blocks: `POST .../docx/v1/documents/{document_id}/blocks/{block_id}/children` with a `children` array. The top-level block's `block_id` equals `document_id`. Common block types: `2` text, `3`/`4`/`5` heading 1–3, `12` bullet, `13` ordered list, `14` code block, `31` table (two-step, below). `32` (table cell) is created automatically; never insert it.
- Tables: create block type `31` with `property.row_size` and `property.column_size`. The response's `data.children[0].table.cells` lists the cell block ids in row-major order. Fill each cell by adding a text block (type `2`) as its child. Limits: at most 5 table blocks per request, and 3 edits per second per document, so wait about 0.4 s between cell writes. Header-row styling is cosmetic in Feishu.
- Update a block: `PATCH .../docx/v1/documents/{document_id}/blocks/{block_id}` with `update_text_elements`.
- Delete blocks: `DELETE .../docx/v1/documents/{document_id}/blocks/{block_id}/children/batch_delete` with `start_index` and `end_index`.

## Token Refresh

The user access token expires every **2 hours**. `charliebot feishu request` handles this itself. On a `401` or an expired-token code (`99991663` or `20005`), it mints an app access token from `app_id` and `app_secret`, exchanges the stored `refresh_token`, writes the new `user_access_token` and `refresh_token` to `credentials.yaml`, and retries the request once. Never mint, print or store a token by hand.

If the refresh fails, the command exits 1 and leaves `credentials.yaml` unchanged. The refresh token's lifetime is the `refresh_token_expires_in` value in the token response, not a fixed period. When it expires, re-authorize as the OAuth2 Re-authorization section states.

## OAuth2 Re-authorization

When the Feishu user token expires or needs new scopes, the agent lists the Feishu user login row of `/host-auth` (a row of `host_auth.browser_logins`) as a login item for the user, linked as `/host-auth#login:<name>`. `charliebot web status set` runs that row's readback first and refuses the item while the login is still valid; a write whose readback fails or times out is refused too and stores nothing. Once the login completes, a successful `user_info` request shows that the new token works:

```bash
charliebot feishu request GET https://open.feishu.cn/open-apis/authen/v1/user_info
```

The scope list below is the canonical record of the scopes the token keeps. Each `consent-url` call names the complete list: a re-consent lists every scope the token keeps, and a scope left out is not requested again. The list is every user scope that this skill's sections use. When a section adds a scope, add it here. A scope that a section names only as a later addition stays out of the list until the user decides to add it.

```bash
charliebot feishu consent-url --scope search:docs:read docx:document wiki:wiki:readonly docs:permission.setting:read docs:permission.setting:write_only im:message:readonly im:message.p2p_msg:get_as_user im:message.group_msg:get_as_user im:chat:readonly search:message offline_access
```

- Each scope must be enabled for the app in the Feishu console before the authorization; otherwise it fails with error `20027`.
- `offline_access` is required to receive a `refresh_token`.
- Feishu does not report which scopes a user token holds, so the list above is the record of the scopes the token should keep.

## URL Parsing

- `https://<tenant>.feishu.cn/wiki/<node_token>`: a wiki node (resolve it first).
- `https://<tenant>.feishu.cn/docx/<doc_token>`: a document (read directly).
- `https://<tenant>.feishu.cn/minutes/<minute_token>`: Minutes, where the token is the last path segment (24 characters).

## Linking with Linear

- **Title format:** `{identifier} {title}`, for example `ABC-123 Example Linear issue title`.
- **Organize by date:** a Feishu doc linked from a Linear issue is a living document. Structure it with **H1 date headers** (for example `# 2026-03-26`), one section per day. New updates append a new date section, and never overwrite a previous date.
- **Use Pacific Time for dates:** date headers use `America/Los_Angeles`, not UTC. Run `TZ=America/Los_Angeles date +%Y-%m-%d` for the date.

## Content conventions

For docs linked to a Linear issue, the division of content between the issue and the doc is defined in the `linear` skill
(Content conventions).
