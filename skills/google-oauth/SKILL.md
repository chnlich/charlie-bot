---
name: google-oauth
description: >
  Use when a Google integration (Gmail, Docs, Sheets, Drive, Calendar) needs its
  OAuth client set up, its refresh token obtained again after expiry, or an
  access token minted at runtime. Use when adding a Google account or choosing
  among several accounts.
version: 1.1.0
---

# Google OAuth

`charliebot google` reads the account table, sends authenticated requests, lists accounts and adds accounts.

## Configuration

- Credentials location: `$CHARLIEBOT_HOME/credentials.yaml`. The `google` section holds the OAuth client and the default
  account; the default account name is `google.name`, or `default` when that key is absent.
- Each added account uses a `google_account_<name>` section; names match `[a-z][a-z0-9-]*` and are unique.
- An added account can hold its own `client_id`/`client_secret` pair, an `owner` (the person the account belongs to),
  and a `primary: true` mark.
- The `google` section belongs to the host owner, the person who runs this CharlieBot. An added account without `owner`
  belongs to that owner; when one section sets `owner`, the `google` section sets `owner` too. On a host with a Discord
  list, each `owner` is a person name from `discord.allowed_users`; on a host that serves several people,
  `slack.allowed_user_ids` lists only the host owner.
- Each owner has one primary account; `charliebot google list` marks it `primary`, and the host owner's primary is the
  default account (`default` mark). Another person's primary is that person's section with `primary: true`, or that
  person's only section.
- `google.docs_default_folder_id` applies only to the default account. Access tokens are minted at runtime and are not
  persisted.

## Runtime Requests

Send every Google API request through `charliebot google request` (see its `--help` for the flags). It calls only the
hosts of its service (the Google APIs that `--help` names) and mints the account's access token inside its own process,
so the token never appears in a command, an output, a run record or model context.

Exit codes: 0 for HTTP 2xx (body on stdout); 1 for another status (redirects are not followed), a network failure or a
token refresh failure, including a pending account; 2 for invalid arguments or an invalid account table; 3 for an
unreadable `credentials.yaml`.

## Accounts

A host holds one or more Google accounts, each with a short unique name. `charliebot google list` prints each account's
name, mark, status, owner and description; `--check` adds each account's email address (a pending account keeps its row
with an empty address). The mark is `default` for the default account and `primary` for the primary account of another
person.

Choose the account before each Google API call:

- When the request names an account, use that account.
- Match the request words against each account name and description.
- The asker is the person who sent the request: in a Discord thread, the `person` that `charliebot discord read` gives;
  outside Discord threads, the host owner.
- When the request names no account, use the primary account of the asker.
- When the asker owns no account, stop, and say that this host holds no Google account of the asker.
- In a Discord thread, give email addresses of the asker's accounts only.
- When the request words match no account, stop and show the account list.
- Name the account behind any Google data you show, including unchecked accounts and the write draft.

## Add or Re-Authorize an Account

The account owner gives consent in a browser; only the owner can do this step. Run `charliebot google consent-url
<name>` (add `--email` when the address is known), send the URL to the owner, and have the owner copy the full URL from
the browser address bar after the redirect to `http://localhost`. Then run `charliebot google exchange-code <name>
--email <email> --redirect-url '<url>' --description '<one line>' [--owner <person>]` and report the email address it
prints. `exchange-code` writes the token only when the consenting account has the given email address.

Two consent errors mean that the OAuth client does not admit the account: `org_internal` (the client accepts only its
organization's users), and `access_denied` with "The app is currently being tested" (the client is in Testing and the
account is not a test user).

A client admits an account of its project's organization (Internal type), any account (External, Production; at most
100 new users while unverified), or a listed test user (Testing); a Workspace administrator can also block a client. On
an error, choose a Desktop-app client that admits the account, put its `client_id` and `client_secret` into the
`google_account_<name>` section, and start again at the consent step. Two clients can share one app name, so name the
blocking client by its `client_id` in the report to the account owner.

## Bootstrap / Re-Authorization

Enable the needed APIs, create an OAuth client of type **Desktop app**, and follow **Add or Re-Authorize an Account**;
the consent flow requests these scopes:

```text
https://www.googleapis.com/auth/spreadsheets
https://www.googleapis.com/auth/documents
https://www.googleapis.com/auth/drive.file
https://www.googleapis.com/auth/gmail.readonly
https://www.googleapis.com/auth/calendar
```

If the GCP project is in Testing mode, the refresh token expires in about seven days. Publish the OAuth consent screen
to Production for non-expiring tokens.
