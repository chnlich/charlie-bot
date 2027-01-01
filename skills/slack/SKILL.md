---
name: slack
description: Use when the user asks to read Slack messages, search Slack conversations, look up Slack users, check DMs, or interact with the Slack workspace.
version: 1.0.0
---

# Slack

Read messages, search conversations, and look up users in the configured Slack workspace through the Slack Web API.

## Configuration

- Tokens: `$CHARLIEBOT_HOME/credentials.yaml`, keys `slack.user_token` (a User OAuth Token, `xoxp-`) and
  `slack.bot_token`.
- Scopes on `slack.user_token`, as the Web API reads them back: `identify`, `channels:history`, `channels:read`,
  `chat:write`, `groups:history`, `groups:read`, `im:history`, `im:read`, `im:write`, `mpim:history`, `mpim:read`,
  `mpim:write`, `search:read`, `users:read`, `files:read`.
- Send every Web API call through `charliebot slack request <METHOD> <URL>` (see its `--help` for flags). The command
  calls only the hosts of its service (`--help` names them) and reads the token inside its own process, so no token
  appears in a command, an output or a run record.
- `charliebot slack request` admits only read methods with `slack.user_token`, and at Slack's MCP server
  only the JSON-RPC methods that list its tools. Post with `slack.bot_token`, which
  carries `files:write` and not `files:read`. A message in the operator's name goes through `charliebot slack draft`;
  `prompts/master.md` "External System Writes" says when it is sent without a click.
  A draft requires the Slack app's MCP switch to be on. Slack marks the post "via <app>". The tool accepts up to
  5000 characters.
  `charliebot slack download` fetches a file on Slack's file host, with either token kind.
- CharlieBot runtime calls use app credentials.

| Exit code | Meaning |
|---|---|
| 0 | A 2xx response whose `ok` is not `false`. |
| 1 | Another status, `"ok": false`, a network failure, or a download answer that is not the file. |
| 2 | Invalid arguments. |
| 3 | `credentials.yaml` is unreadable or the chosen `slack` key is missing. |

## Reading

- A `conversations.replies` response gives each message a `role` (`operator`, `colleague` or `other`) from the server's
  Slack config.
- To read a whole search window, use `count=100` and raise `page` to `pagination.page_count`.
- A file the token cannot see comes back as a sign-in page: `charliebot slack download` then exits 1, writes no file
  and names the missing scope.

## Important Workarounds

- Find a DM channel in the user-token DM list by its `user` field, the peer's user id. The operator-bot DM is the
  channel whose `user` is the bot's user id; resolve that id from bot-token `auth.test` (`user_id`) rather than
  hard-coding it. The channel whose `user` is the operator's own id is the operator's self-DM, where the bot cannot
  post.
- A message that a session starts to the operator goes through `charliebot slack reply` (`prompts/web_reply.md`, When to
  reply); a session's bot-token `chat.postMessage` into that DM is refused.
- A one-person bot DM with another person opens or resumes through bot-token `conversations.open` with the recipient's user
  id in `users` (`im:write`); the bot posts to the returned channel, not one derived from the operator's self-DM.
- A DM to another person that the operator must follow opens a group DM with that person and the operator: bot-token
  `conversations.open` with both user ids. The Slack app needs the scope `mpim:write`. This group shape differs from the
  one-person bot DM.
- Resolve a private channel by its ID, because channel listings can omit it while its history stays readable.
- The bot-token listing shows which private channels allow posting; a channel member runs `/invite @<bot>` to let the
  bot post in one. Public channels accept posts without bot membership.
- A bot post that starts a conversation other people read mentions the operator: `charliebot slack request` refuses
  such a `chat.postMessage` without the mention. A later post in the bot's own announcement thread goes without the
  operator mention.
- A mention notifies only the conversation's members: when a post asks a colleague to act, mention them as `<@USERID>`
  so Slack notifies them. Correct a sent post in place with `chat.update`.
- A draft or a `slack request` post attaches no listener. A session that wants the answers runs `charliebot slack listen
  <link>` where the bot is, else a trigger on `charliebot slack wait-answer <link>`; the line after a send names which.
