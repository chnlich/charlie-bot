---
name: gmail
description: >
  Use when the user asks to read, search, or list Gmail messages, threads, or labels.
  Readonly access only — no sending or modifying.
version: 1.1.0
---

# Gmail

Read and search Gmail messages, threads, and labels through the Gmail API, with a selected Google account. Readonly
scope
only: this skill neither sends nor modifies mail.

## Configuration and Accounts

The shared credential configuration, the account choice, and re-authorization are defined once in the **google-oauth**
skill (Runtime Requests, Accounts, Add or Re-Authorize an Account). Send every request through
`charliebot google request`, and pass `--account <name>` for a non-default account.

Base: `https://gmail.googleapis.com/gmail/v1/users/me`. To read a whole time window, follow `nextPageToken` with the
same `q`; `resultSizeEstimate` is not a count. Message body data is base64url.
