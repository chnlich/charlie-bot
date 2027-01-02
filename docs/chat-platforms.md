# Chat Platforms

CharlieBot answers chat threads on Slack, Discord and Feishu. A person mentions the bot, a session takes that thread, and the session reads it and replies in it. This document is what a contributor reads before adding a platform, and what an operator reads to set the platform apps up. The [Discord entrypoint guide](discord.md) is the operator path for Discord.

The shape:

- **One shared core** (`rust/crates/features/chat_threads/src/thread_entry.rs` and `rust/crates/features/chat_threads/src/listener/`) owns what every platform does the same way.
- **One adapter module per platform** (`rust/crates/features/chat_threads/src/platforms/{slack,discord,feishu}`) owns what differs: its connection, event parsing and API calls.
- **GitHub pull requests** are places a session can listen to, but no thread platform ([GitHub pull requests](#github-pull-requests)).

---

## Why one core

A summon binds a platform thread to a session, and the rules around that binding are the same on every platform: which session a message reaches, when the session wakes, what it must read before it replies, where a reply may go, and what happens after a restart. One core keeps those rules in one place.

The shared listener and reply code reach a platform through its `ChannelDriver` (`rust/crates/features/chat_threads/src/driver.rs`) and the `ThreadAdapter` that the driver builds.

---

## The core's flow

- **Summon**: an `@` from an admitted person, in a place no session listens to, creates a session for the thread, or reuses and unarchives the one that thread had. The first input carries the thread's unread messages from before the mention, then the mention. The session listens to the thread from then on and its first round starts (`rust/crates/features/chat_threads/src/thread_entry.rs`).
- **Who wrote it**: every chat input names the platform, the writer and the writer's `sender_role`: `operator` (an account in the platform's allow list), `bot`, or `other`. The session reads the role and never judges the sender itself (`rust/crates/features/chat_threads/src/listener/sender_role.rs`, `rust/crates/features/chat_threads/src/listener/sender_opener.rs`).
- **Places**: a session may listen to any number of threads and channels or groups, on any platform, and each place belongs to one session. Besides a summon and an operator direct message, `charliebot <platform> listen <link>` adds a place (`PUT /api/sessions/<id>/listener`); `--move` takes it from the session that holds it (without it the command is refused with 409, naming the holder). `DELETE /api/sessions/<id>/listener?platform=&place=` removes a place. The command is described by its `--help` (source: `rust/crates/infra/cli-common/src/listen.rs`).
- **Which thread a call means**: a single thread on the chosen platform is the default. The original summon thread counts even after detaching it, but a reply there fails with 409 if another session holds it. With several choices or a whole channel or group, use `--thread MESSAGE_ID` on replies, Discord and Feishu reads, and Feishu downloads. Each arriving message gives the value to use. A single channel can resolve a new thread id even without a previous message. An ambiguous choice gets 422 (`rust/crates/features/chat_threads/src/listener/thread_choice.rs`).
- **Elone**: an elone moves every place of a session to its successor. Labels, read points and waiting messages follow the places. A clone moves nothing (`rust/crates/runtime/session-api/src/listener_move.rs`).
- **Follow**: a later message in a listened place reaches its active session, whoever wrote it, except the session's own posts. A thread's own listener wins over the channel's. The session wakes once per batch (`rust/crates/features/chat_threads/src/thread_base.rs`): 10 seconds after the newest message, and at most 300 seconds after the first. A person's `@` in a listened place starts a round at once (`rust/crates/features/chat_threads/src/listener/arrival.rs`, `rust/crates/features/chat_threads/src/listener/mention.rs`).
- **Read-only turns**: a run is read-only when its inputs carry a chat message from a person other than the operator (`sender_role: other`). A run with no such message in its inputs is a full turn, whatever the thread history holds. The prompt contract carries the boundary; the server refuses no request because of it (`rust/crates/features/chat_threads/src/listener/turn.rs`).
- **Read before reply**: a reply is refused, and posts nothing, while the core cannot trust that the session saw the thread. The checks run in this order, and each refusal is recorded on the session (`rust/crates/features/chat_threads/src/listener/reply.rs`):
  - 502 `thread_read_failed`: the thread cannot be read;
  - 412 `stale_thread`: the session has unread messages it would take, including stored messages no turn has claimed. For a channel thread without a read point, only messages since attachment or move count (`rust/crates/features/chat_threads/src/listener/reply_list.rs`). The refusal lists them; acknowledging them (`charliebot slack ack --message-id`, or `charliebot discord read` / `charliebot feishu read`) releases it. An acknowledgement that names an unknown id, or skips an older listed one, is refused with 422;
  - 403 `operator_absent`: no listed account passes the presence check. Slack and Feishu check membership, and Discord checks permission to view the parent channel (`rust/crates/features/chat_threads/src/platforms/discord/presence.rs`). The operator's own direct-message place always passes;
  - 409 `answered_message_missing`: the message being answered is not in the thread, for example because it was deleted;
  - 422 `wrong_language`: a reply into an existing thread whose language differs from the one the thread sets posts
    nothing (`rust/crates/features/chat_threads/src/listener/reply_language.rs`). The person's messages since the
    bot's own last post decide the language first, then the thread's messages that are not the bot's own (alerts
    and other bots included), then the bot's own posts, and English when nothing sets one; two languages among the
    deciding messages leave the reply's language open, and a reply too short or mixed to show a language posts as
    written. The refusal names the expected language and what set it; write the reply in that language, or pass
    `--keep-language "<reason>"` to post it as written.
- **Reply**: the text posts into the thread, split at the platform's per-message limit. A failed thread post gets two retries before a 502. Repeating a keyed request to the same target reuses the recorded reply (`rust/crates/features/chat_threads/src/thread_entry/delivery.rs` and `repeat_key.rs` in that directory).
  - Publish files with `charliebot publish` for other readers. A file-server link passes the audience check only in the operator's DM or a Slack conversation whose member list contains nobody outside the allow list and the bot. A disallowed link rejects the whole reply with 422. Missing files fail even in a DM, and linked pages still need to pass the page checks (`rust/crates/features/chat_threads/src/thread_entry/file_links.rs`).
  - Slack replies take `--image` pictures. If a picture or a later part of such a reply fails, CharlieBot tries to retract the posts. If it removes a new DM root, the next reply starts a new DM (`rust/crates/features/chat_threads/src/thread_entry/pictures.rs`). A reply without pictures keeps the parts already posted.
  - A Feishu reply with `--chat <CHAT_ID>` starts a new message in that group's main chat and listens to its thread. The result includes `message_id`. Later parts go into that thread and the other places stay attached (`rust/crates/features/chat_threads/src/thread_entry/reply_send.rs`). The bot must be in the group (403 otherwise), and a person from `feishu.allowed_users` must be too.
- **Acknowledgement (👀)**: a summon, or a person's `@` in a listened place, gets a reaction on the message: `eyes` on Slack, 👀 on Discord, `OnIt` on Feishu. A bot's `@` in a listened place gets none. It is removed when the reply or the no-reply notice answers it, and in any case when the turn that received it ends (`rust/crates/features/chat_threads/src/thread_entry/reply_parts.rs`, `rust/crates/features/chat_threads/src/thread_entry/turn_end.rs`).
- **Turn end**: a turn that received a mention and posted no reply in its thread is asked once more. If it still posts none, the thread gets a one-line notice. No notice goes out when a reply was refused (the refusal on the session is the outcome) or when a clean round answers an `other` person. A failed or quota-ended turn follows the same two steps. The server does not see a post made with the platform's client directly, so only the platform reply command counts (`rust/crates/features/chat_threads/src/thread_entry/reply_check.rs`).
- **Crash replay**: a turn-end check interrupted by a restart can resume from its recorded block (`rust/crates/runtime/tasks/src/turn_hooks.rs`). After a restart, a summon that no finished turn received is reported in its thread as lost, and the thread is asked to mention the bot again (`rust/crates/features/chat_threads/src/thread_entry.rs`).
- **Reconnect**: on every connect, and when a session is reopened, listened places catch up on the messages missed. A thread catches up when its newest message is at most 7 days old. A channel or group reads its top-level posts from 7 days back, or from its read point when that is older; a thread in it with no read point counts only what was posted since the session began to listen. On connect an archived session is skipped, except for its operator direct-message place (`rust/crates/features/chat_threads/src/listener/backfill.rs`, `rust/crates/features/chat_threads/src/listener/catch_up.rs`).
- **Own posts**: a session's posts are recorded so that their echo is not taken as new input (`rust/crates/features/chat_threads/src/listener/own_post.rs`). Slack and Discord also recognise the bot's identity on a post with no record. Feishu does not, so such a post arrives as someone else's.
- **Client base**: tests point a platform's client at a fake endpoint through the API base override (`rust/crates/runtime/services/src/hooks/runtime_hooks.rs`).

---

## The adapter contract

A platform describes itself with one `ThreadPlatform` value and one `ThreadAdapter` implementation, both defined in `rust/crates/features/chat_threads/src/thread_base.rs`, where each field and method is documented. Each platform's value sits in its `thread_contract.rs`.

### `ThreadPlatform` fields

The fields cover the platform's names and event types, its reply command, how its message ids sort, the names of its stored origin and summon-block keys, how mentions and links are written, and the text a summon stores when its message has none (an attachment alone). A summon with text stores the message's own text.

The values a user or operator meets:

| | Slack | Discord | Feishu |
|---|---|---|---|
| Reply command | `charliebot slack reply` | `charliebot discord reply` | `charliebot feishu reply` |
| Characters per message | 40000 | 2000 | 30000 |
| Scope doc under `prompts/` | `slack_reply_scope.md` | `discord_reply_scope.md` | `feishu_reply_scope.md` |

The scope doc states what personal information may enter the platform's threads. A file of the same name under `$CHARLIEBOT_HOME/prompts/` replaces the repository's.

### `ThreadAdapter` methods

An adapter posts a message, lights and removes the acknowledgement, reads a thread, says whether the operator is present, and turns a stored origin into a postable address. It must also identify the posting session, find a keyed post, and supply the platform and log fields. Optional capabilities include recognising older posts by bot identity, naming senders, reading who can open a link, opening the operator's direct message or a new group message, and uploading, sharing and retracting posts. The implementations are `platforms/slack/thread_adapter.rs`, `platforms/discord/discord_listener.rs` and `platforms/feishu/adapter.rs` under `rust/crates/features/chat_threads/src/`.

### What a platform module owns outside the adapter

- **The connection loop**: Slack holds a Socket Mode websocket (`platforms/slack/slack_listener.rs`), Discord a gateway websocket (`platforms/discord/discord_listener.rs`), Feishu a long connection (`platforms/feishu/listener.rs`). Each reconnects by itself. Discord stops on a close code that retrying cannot fix, and does not start without the Message Content intent.
- **Event parsing and admission**: which events are messages, and who may summon (`slack_listener.rs` and `colleague.rs`, `discord_listener.rs`, `listener_intake.rs` for Feishu).
  - Slack: a person in `slack.allowed_user_ids` may summon. Another person may too, when a listed person is a member of the channel and the thread holds a message from or mentioning a listed person. If handling a listed sender’s mention or follow-up fails, CharlieBot tries to send the first listed id a DM.
  - Discord: a person in `discord.allowed_users` may summon, from a channel, thread or forum post. In a text or announcement channel the bot opens a thread from the mention.
  - Feishu: a person in `feishu.allowed_users` may summon, in a group.
  - An active listener in a shared channel, group or thread accepts messages from unlisted people on all three platforms. On Discord, for example, a person outside `discord.allowed_users` gets `sender_role: other` (`rust/crates/features/chat_threads/src/listener/arrival.rs`).
- **Identity**: each platform derives a stable session id from the thread's coordinates, so mentioning the bot again in a thread reaches the same session (unless the thread was moved to another), and labels the session after the platform and channel or chat.
- **The stored origin and summon block**: its `metadata.rs` and `thread_contract.rs`.
- **The thread reply contract**: the platform's own instructions, followed by the scope doc, `prompts/thread_reply_redline.md` and `prompts/thread_reply_format.md`, read for manager turns with a platform contract (`rust/crates/features/chat_threads/src/turn_contribution.rs`).
- **The service start and stop**: the entrypoint starts only with the platform's credentials and a non-empty allow list (`driver.rs`, `rust/crates/features/chat_threads/src/channel_service.rs`).
- **The CLI, internal endpoints and reply event**: `cli.rs` and `api.rs`; a posted reply renders in the session view as a `thread_reply` row that names its platform (`rust/crates/features/chat_threads/src/reply_event.rs`).

---

## The operator's direct-message place

A session with neither a listened place nor a summon thread on the chosen platform can still reach the operator: `charliebot <platform> reply` opens the one-to-one chat between the bot and the operator, posts the reply there as a new message, and listens to that message's thread. The DM recipient is the first entry of the platform's allow list (`rust/crates/features/chat_threads/src/listener/operator_dm.rs`).

- **Start**: the read-before-reply check does not run on the opening reply, because there is nothing to have read. `--thread` on such a session is refused with 409. An agent may open a direct message only for its own session (403). A step that fails after the message posted fails the command and says where the message is.
- **Answers**: the operator's replies in that thread wake the session without an `@`. An answer arriving before registration finishes can complete it and reach the sending session.
- **Presence and links**: the operator counts as present and file-server links pass the audience check with no member read.
- **No receiver**: if no listener or pending registration takes an operator answer in a bot-started thread, CharlieBot tries to start that thread’s session to relay the words. A notice says whether it succeeded. If it failed, resend the message on the web page. A message that answers no bot message starts nothing, and the thread says to reply in the thread of the message being answered. That line is Chinese or English to match the words, and posts once per message. Other people and bots get nothing (`rust/crates/features/chat_threads/src/listener/operator_dm_unreceived.rs`).
- **Archived session**: the operator's message in an archived session's direct-message place, or in its own thread, reopens it without an `@`. A thread is its own if it listens to that specific thread or has posted in it. A person’s `@` there reopens it too, including archived ancestors. An `@` elsewhere in a channel it listens to goes through normal summon admission instead, and the archived session keeps its channel for a later unarchive. Other messages leave it archived (`rust/crates/features/chat_threads/src/listener/own_thread.rs`).
- **Stalled work**: listening to a direct message alone does not count as waiting for something, so such a session is still reminded when it stalls (`rust/crates/features/web_reply/src/pending_wake.rs`).
- **Relayed quotes**: `charliebot session dialog` shows each chat message's `sender_role`, so a session can check that quoted words are the operator's own (`rust/crates/app/cli/src/commands/session_dialog.rs`).
- **Discord chains**: a Discord DM has no threads, so a place is a chain of replies under its root message. The operator answers a session by replying to one of its messages. Sessions sharing the DM do not see each other's messages, and the lookup follows at most 32 messages including the incoming reply and the session post. Reply directly to the bot if the chain breaks (`rust/crates/features/chat_threads/src/platforms/discord/operator_dm.rs`).
- **Feishu chains**: a Feishu place is likewise one reply chain, and the session's answers open no topic. A chain is read from the chat's newest messages, at most ten pages back. On both platforms a failed chain read is logged and never gets the line that asks for a reply in a thread; on the No receiver path it can post the line that asks for the answer again on the web page (`rust/crates/features/chat_threads/src/platforms/feishu/operator_dm.rs`, `rust/crates/features/chat_threads/src/listener/operator_dm_unreceived.rs`).

---

## Feishu

Feishu fills the same contract. What differs for the people using it:

- Feishu can redeliver an event after three seconds, so CharlieBot acknowledges it before handling it (`rust/crates/features/chat_threads/src/platforms/feishu/listener.rs`). An app without the bot capability logs one error and does not listen until the capability is turned on in the developer console and the server restarts.
- A summon is a person's `@` of the bot in a group. The session is keyed by the topic's root message and labelled `Feishu · <chat_id>`. Feishu creates the topic on the bot's first reply.
- A plain quote reply (no topic) belongs to the quoted root's topic when a session listens to that topic.
- The reply reads the group's member list fresh and refuses when no person from `feishu.allowed_users` is a member. When a member name is unavailable, a sender label can fall back to an alias or open id (`rust/crates/features/chat_threads/src/platforms/feishu/adapter.rs`).
- A name (`@name`) or configured alias (`@alias`) that uniquely identifies a group member becomes a native mention (`rust/crates/features/chat_threads/src/platforms/feishu/mentions.rs`).
- Besides `reply`, `listen` and `read`, `charliebot feishu` has `download` (a file into the session directory) and `check`; `consent-url` starts user authorization, `exchange-code` obtains tokens and `request` uses the user token (`rust/crates/features/chat_threads/src/platforms/feishu/cli.rs`).

## Feishu app setup

A Feishu bot is one app in the Feishu Open Platform console. Whichever way the app is created, it needs these settings:

- The bot capability (机器人) turned on.
- Events delivered by long connection (使用长连接接收事件), with the event `im.message.receive_v1` subscribed under app identity. The console calls this event 接收消息 v2.0.
- Seven API scopes:
  - `im:message.group_msg` (a sensitive scope): every message that users post in the groups the bot is in. Mention-only access misses ordinary follow-ups. Group history also requires this scope.
  - `im:message:readonly`: read thread messages, get one message, and download images and files.
  - `im:message:send_as_bot`: reply as the bot inside a thread, and post a new message in a group the bot is in.
  - `im:message.reactions:write_only`: add and delete the `OnIt` acknowledgement reaction.
  - `im:chat.members:read`: read a group's member list, which the reply gate, the `@`-mention rewrite and the sender labels read fresh.
  - `im:chat:readonly`: read a group's name and tenant key, which `charliebot feishu reply --chat` and `charliebot feishu listen` need.
  - `im:message.p2p_msg:readonly`: receive the messages people send the bot in a one-to-one chat (The operator's direct-message place). Without it the operator's answers never arrive.

Two ways create the app:

- **Custom app (自建应用).** In the console, create a custom app. Turn on the bot capability, set the event subscription to long connection, subscribe to `im.message.receive_v1`, and request the seven scopes. Feishu accepts the long-connection setting only while a client holds a connection to the app, so configure the credentials and at least one allowed user as below and start CharlieBot before saving that setting.
- **One-click agent app.** Feishu's agent-integration guide (https://open.larkoffice.com/document/mcp_open_tools/integrating-agents-with-feishu/overview.md) creates the app from a link or a QR code. The link expires after ten minutes and works for one user. The preset covers the bot capability, long-connection delivery, `im.message.receive_v1`, and these messaging scopes: `im:message:readonly`, `im:message:send_as_bot`, `im:message.group_at_msg:readonly`, `im:message.p2p_msg:readonly`, and `im:resource`. Compare the actual grants with the list above and add missing permissions in the console. Check group history, group information, member access and reactions even if the preset already lets the bot send messages.

Publish a new app version for changes to capabilities, subscriptions or scopes. Where enterprise approval is required, ask an administrator to approve that version before testing.

Then set up CharlieBot:

1. Put the app's values in `credentials.yaml` under `feishu:` as `app_id` and `app_secret`.
2. Add the bot to a group (the group's settings, then 群机器人, then 添加机器人).
3. List each person allowed to summon the bot in the host configuration under `feishu.allowed_users`, mapping their Feishu open_id (the `ou_` id) to the person's name. Only a listed person's `@` opens a session; an `@` from anyone else in a place no session listens to is dropped. An active group or topic listener still takes every sender’s messages. The reply side still reads the group's member list and refuses a reply when no listed person is among the members. An empty map leaves the Feishu feature unconfigured. The first entry is the DM recipient: a session's direct message goes to that person, and only their direct messages reach a session.
4. Restart CharlieBot after configuration changes. Run `charliebot feishu check` to verify the tenant token, bot identity, long-connection endpoint and nonempty allow list (`rust/crates/features/chat_threads/src/platforms/feishu/commands.rs`). It exits 1 until every check passes.

## Discord app setup

The operator's direct-message place needs, on top of the bot token (`discord.bot_token` in `credentials.yaml`) and `discord.allowed_users`, whose first key is the operator:

- **Intent.** The listener requests the gateway intent `DIRECT_MESSAGES`, which delivers DM messages. DM text arrives without the privileged Message Content intent, which the listener already requires for server channels.
- **A shared server.** Discord lets the bot message the operator only when they share a server and the operator accepts direct messages from its members. Otherwise the send fails with Discord's error (code 50007 or 50278), and the reply command reports it.

## Slack app setup

The operator's direct-message place needs two additions to the Slack app's configuration, on top of the Socket Mode setup the thread listener already uses (`slack.app_token` for the connection, `slack.bot_token` for the API calls, both in `credentials.yaml`; `slack.allowed_user_ids` in the host configuration, whose first id is the operator):

- **Event.** Subscribe the bot event `message.im` under Event Subscriptions → Subscribe to bot events. Slack delivers a direct-message message as a `message` event whose `channel_type` is `im`; without the subscription the socket learns of DM replies only at its reconnect backfill. Slack never sends `app_mention` for a DM.
- **Scopes.** The bot token needs `im:history` — the `message.im` event and the `conversations.replies`/`conversations.history` reads of the DM thread — and `im:write` — `conversations.open`, which resolves the existing operator DM channel or creates it. The presence and link-audience checks compare the DM channel id instead of reading members, so `im:read` is not needed.

Adding an event or a scope can require reinstalling the app to the workspace before it takes effect. An operator’s direct message that matches neither a listener nor a pending registration takes the No receiver path (The operator's direct-message place).

A thread the session listens to in a multi-person direct message needs `mpim:read` for the operator-presence check. Without it the check passes only when the thread holds a message from or mentioning the operator.

## GitHub pull requests

A pull request is a place a session can listen to, but GitHub is no thread platform: it registers a `ListenerPlatform` and no `ChannelDriver`, so it has no summons, no connection and no reply command (`rust/crates/features/github/src/listen/`). Attach, move and remove work as for chat places.

- **Attach**: `charliebot github listen <PR link> [--move]`, or the dialog's link field. A worker run's request attaches the pull request to the manager that dispatched the worker. The agent `gh` wrapper runs the command when a call creates a pull request; a pull request of the CharlieBot repository starts none.
- **Poll**: the server polls once a minute through the host's `gh` login. A failed query is tried again at the next poll and a rate limit waits for its reset; of the errors, only a not-found answer ends a listening (`poll.rs`).
- **News**: inline review findings, a person's comment, review, approval or change request, failed checks on the head, a new merge conflict, and a merge or close. A bot's summary with no finding, a passed check and the posts of our own accounts (the `gh` login and `github.app_login`) are none (`news.rs`).
- **End**: a pull request that has been merged or closed for 15 minutes is read once more and dropped. Pending messages and wakes remain. A session that listens to a pull request waits to archive itself until the last one leaves; archiving it by hand drops its pull requests.

## Adding a platform

1. Add the platform key to `rust/crates/infra/core/src/event_types.rs`, including `THREAD_PLATFORM_KEYS` and `ARRIVAL_PLATFORM_KEYS`, and the service name to `rust/crates/runtime/services/src/service_names.rs`.
2. Create the module under `rust/crates/features/chat_threads/src/platforms/` and declare it in `platforms/mod.rs`.
3. Describe the platform with one `ThreadPlatform` value and implement `ThreadAdapter` over the platform's client. A platform with an operator direct message implements the methods for it and `operator_dm_key` on its driver. Add the scope doc under `prompts/`; without it the reply contract fails to build.
4. Add the origin type and its field name in `metadata.rs`.
5. Write the event parsing and admission rules. Use the shared intake judgment (`backfill::takes`), so the 412 list holds nothing the listener would not take.
6. Implement `ChannelDriver`: the `configured` gate, the connection loop (reconnect with backoff, and catch listened places up on every connect), the lost-summon backfill, the contract's platform part, the adapter, the link reader, the reopen catch-up and the operator ids.
7. Derive the session id from the thread's coordinates (`rust/crates/features/chat_threads/src/summon.rs`) and choose the session label.
8. In the module's `register()` (`entry.rs`), register each of:
   - the service, `ChannelService::<YourDriver>` (`registry.service`);
   - the internal routes (`registry.router`);
   - the config section (`registry.config_section`);
   - the origin field as a `MetadataSlot` with its validator (`registry.metadata_slot_with_validator`);
   - the thread origin field (`registry.thread_origin_field`);
   - the listener platform, `ChannelListenerHook::<YourDriver>` (`registry.listener_platform`);
   - the turn contribution, `ChannelTurn::<YourDriver>` (`registry.turn_contribution`), which answers the `thread-reply` turn-end check.
9. List the package in `rust/crates/app/wiring/src/entry.rs`, and name the platform in `rust/crates/features/chat_threads/src/link_platforms.rs` so the listener dialog offers it. Teach `web/features/chat_threads/templates/chat_threads/listener-ui.js` its link form: the dialog's Save stays disabled for a form it does not know.
10. Add the CLI group (reply, read or ack, `listen` from `rust/crates/infra/cli-common/src/listen.rs`) and dispatch it in `rust/crates/app/cli/src/main.rs`.
11. Define reply and acknowledgement event names in `rust/crates/infra/core/src/event_types.rs` and expose them in the module’s `event_types.rs`. The store, other features and the web page also list the chat platforms by hand (`rust/crates/runtime/store/src/chat_event_type.rs` is one): search `rust/crates/` and `web/` for `discord`, ignoring case, and add the new platform beside it.
12. Add tests. The core is covered with a synthetic platform in `rust/crates/features/chat_threads/src/thread_entry/tests.rs`; mirror `rust/crates/features/chat_threads/src/platforms/discord/discord_listener_tests.rs` for the platform's own.

---

## Telegram mapping

This section describes a proposed integration. CharlieBot has no Telegram adapter. These are proposed CharlieBot choices. Check the [Bot API](https://core.telegram.org/bots/api) before building.

- **Thread.** A forum topic in a supergroup with topics enabled (`message_thread_id`), or a reply chain in a plain group (its root message id). The session id derives from the chat id plus the thread id (`rust/crates/features/chat_threads/src/summon.rs`).
- **Message ids.** Integers unique per chat, so `id_key` takes the Discord row's integer ordering (`Snowflake`), not Slack's string sort.
- **Summon.** A `mention` entity naming the bot's username, or a reply to one of the bot's messages.
- **Ack.** `setMessageReaction` with 👀 (Bot API 7.0 and later) — the same lit-at-summon, cleared-when-settled contract the current adapters implement (see Acknowledgement under The core's flow).
- **Post.** `sendMessage` with `message_thread_id`; set `max_post_chars` to 4096 characters per text message.
- **Linked pages.** The round publishes each page with `charliebot publish` and writes the printed URL into the reply; the reply path posts the text as written and refuses a CharlieBot file-server link with 422, as on the other platforms where the audience includes other readers. The adapter needs no file upload (`sendDocument`).
- **Reading the thread.** The Bot API has no history read, so `read_thread` needs a local store of the messages the bot received, kept per followed thread. This is the main divergence from Slack and Discord, whose adapters read the platform's history API.
- **Follow visibility.** [Privacy mode](https://core.telegram.org/bots/features#privacy-mode) is on by default and hides ordinary group conversation. To follow a thread, make the bot a group admin or turn privacy mode off and re-add the bot to the group.
- **Connection.** `getUpdates` long polling or a webhook, instead of the websocket the current listeners hold open.
