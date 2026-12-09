---
name: gmail
description: >
  Use when the user asks to read, search, or list Gmail messages, threads, or labels.
  Readonly access only — no sending or modifying.
version: 1.1.0
---

# Gmail

Read and search Gmail messages, threads, and labels through the Gmail API, with a selected Google account. Readonly scope
only: this skill neither sends nor modifies mail.

## Configuration and Accounts

The shared credential configuration, the account choice, and re-authorization are defined once in the **google-oauth**
skill (Runtime Requests, Accounts, Add or Re-Authorize an Account). Send every request through
`charliebot google request`, and pass `--account <name>` for a non-default account.

## Operations

Base: `https://gmail.googleapis.com/gmail/v1/users/me`.

- List messages: `GET /messages?maxResults=10`. Put a Gmail search expression in `q`, such as `q=from:<sender address>`.
- Read a whole time window: `messages.list` returns up to 500 messages per page, and the default is 100. Its
  `resultSizeEstimate` is an estimate, not a count. Pass each response's `nextPageToken` as `pageToken`, with the same
  `q`, until a response carries no `nextPageToken`.
  Source: https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/list.
- Read a message: `GET /messages/{id}?format=full`. A simple message carries its body in `payload.body.data`. For a
  multipart message, walk `payload.parts[]` for `text/plain` (fall back to `text/html`), and read `parts[].body.data`.
  The data is base64url, so convert `_-` to `/+` before `base64 -d`.
- Read a thread: `GET /threads/{id}?format=full`. It returns every message in the thread.
- List labels: `GET /labels`.
