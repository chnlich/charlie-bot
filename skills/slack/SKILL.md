---
name: slack
description: Use when the user asks to read Slack messages, search Slack conversations, look up Slack users, check DMs, or interact with the Slack workspace.
version: 1.0.0
---

# Slack

Read messages, search conversations, and look up users in the configured Slack workspace through the Slack Web API.

## Configuration

- Tokens: `$CHARLIEBOT_HOME/credentials.yaml`, keys `slack.user_token` (a User OAuth Token, `xoxp-`) and `slack.bot_token`.
- Scopes on `slack.user_token`, as the Web API reads them back: `identify`, `channels:history`, `channels:read`, `chat:write`, `groups:history`, `groups:read`, `im:history`, `im:read`, `im:write`, `mpim:history`, `mpim:read`, `mpim:write`, `search:read`, `users:read`, `files:read`.
- Send every Web API call through `charliebot slack request <METHOD> <URL>`. The command reads the token inside its own process, so no token appears in a command, an output or a run record. It uses `slack.user_token` by default; `--token bot` selects `slack.bot_token`. `--data-file` sends a body from a file, and `--header 'NAME:VALUE'` adds a header.
- CharlieBot runtime calls use app credentials.
- `charliebot slack request` admits only read methods with `slack.user_token`. Post with `slack.bot_token`, which carries `files:write` and not `files:read`.
- A message in the operator's name goes through `charliebot slack draft`.
- `charliebot slack download` fetches a file on Slack's file host, with either token kind.

| Exit code | Meaning |
|---|---|
| 0 | A 2xx response whose `ok` is not `false`. |
| 1 | Another status, `"ok": false`, a network failure, or a download answer that is not the file. |
| 2 | Invalid arguments. |
| 3 | `credentials.yaml` is unreadable or the chosen `slack` key is missing. |

## Endpoints

- Auth: `auth.test`.
- Users: `users.list?limit=200`. Match a name against `real_name`, `name`, and `profile.display_name` (case-insensitive).
- Channels: `conversations.list?types=public_channel,private_channel&limit=200`.
- Direct messages: `conversations.list?types=im&limit=200` with `slack.user_token` lists the operator's DM channels; each channel's `user` field holds the peer's user id from the operator's view.
- Read: `conversations.history?channel=CHANNEL_ID&limit=50`, and `conversations.replies?channel=CHANNEL_ID&ts=THREAD_TS` for a thread. Use `oldest` and `latest` (Unix timestamps) for a date range and `cursor` to paginate. A `conversations.replies` response gives each message a `role` (`operator`, `colleague` or `other`), taken from the sender's listing in the server's Slack config.
- Search: `search.messages?query=QUERY`. Modifiers include `from:username`, `in:#channel`, `before:2026-01-01`, `after:2026-01-01`, and `has:link`. A page holds at most 100 messages: `count` defaults to 20 and takes up to 100. To read a whole window, send the same `query` with `count=100`, and raise `page` from 1 until it reaches `pagination.page_count`.
  Source: https://docs.slack.dev/reference/methods/search.messages.
- Files: a message's `files[]` entry carries `url_private` or `url_private_download`. Pass that URL to `charliebot slack download '<url>' --output <path>`. The command admits only Slack's file host and uses `slack.user_token`, which carries `files:read`. When a token lacks `files:read` or cannot see the file, Slack answers with a sign-in page or a redirect. The command then exits 1, writes no file, and names the missing scope.

## Important Workarounds

- Find a DM channel in the user-token DM list by its `user` field, the peer's user id. The operator-bot DM is the channel whose `user` is the bot's user id; resolve that id from bot-token `auth.test` (`user_id`) rather than hard-coding it. The channel whose `user` is the operator's own id is the operator's self-DM, where the bot cannot post.
- A one-person bot DM opens or resumes through bot-token `conversations.open` with the recipient's user id in `users` (`im:write`); the bot posts to the returned channel, not one derived from the operator's self-DM.
- A DM to another person that the operator must follow opens a group DM with that person and the operator: bot-token `conversations.open` with both user ids. The Slack app needs the scope `mpim:write`. This group shape differs from the one-person bot DM.
- Resolve a private channel by its ID, because channel listings can omit it while its history stays readable.
- The bot-token listing shows which private channels allow posting; a channel member runs `/invite @<bot>` to let the bot post in one. Public channels accept posts without bot membership.
- A mention notifies only the conversation's members.
- When a post asks a colleague to act, mention them as `<@USERID>` so Slack notifies them. Correct a sent post in place with `chat.update`.
