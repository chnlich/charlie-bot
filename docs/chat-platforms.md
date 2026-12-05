# Chat Platforms

This document is what a contributor reads before adding a chat platform to CharlieBot. It explains why the thread entrypoint is one shared core plus one thin adapter per platform, what the core owns, what an adapter must supply, how Slack, Discord, and Feishu fill that contract, and how Telegram would map onto it. It is written from the code in `rust/crates/features/chat_threads/src/thread_entry.rs`, `rust/crates/features/slack/src/slack_listener.rs`, `rust/crates/features/discord/src/discord_listener.rs`, and `rust/crates/features/feishu/src/listener.rs`.

---

## Why one core

A summon binds one platform thread to one session: the session is created for (or reattached to) that thread, and every round it runs reads and answers that same thread. The shared core owns one session per thread, the follow triggers that wake the session when new messages arrive, the read-before-reply gate, reply delivery, the turn-end reply check, and the lost-summon report after a restart. A platform module supplies only what differs: its connection, event parsing, and API calls for posting, reactions, and reading the thread.

The dependency direction is one way. The platform crates depend on the core (`rust/crates/features/slack`, `rust/crates/features/discord`, and `rust/crates/features/feishu` each depend on `rust/crates/features/chat_threads`); the core never depends on a platform crate. Each platform contribution answers the shared `thread-reply` turn-end check in process with its own platform contract. The master queue runs the names in `hooks/turn_end.json` before it writes `master_done`; the platform contribution owns notice delivery and the existing failure and quota path.

---

## The core's flow

The core owns the whole life of a thread-bound session. Each step below names the core function that implements it; the platform side only feeds events in and carries posts out through its adapter.

- **Summon** — `accept_summon` resolves the session (create, unarchive, or reuse), moves the thread's listener read point past the mention (`claim_thread_for_mention`), cancels armed follow triggers (`consume_mention`), groups the session under its label (`ensure_group`), persists the summon event, and fires the round and the ack eye as logged tasks.
- **Follow** — `arrival::resolve` finds the listener of a message's place: the thread's listener file first, then the channel's, under the store's control lock (`listener/arrival.rs`). The platform's intake takes the message when the listener takes it (`listener_intake::handle_message` for Slack, `accept_gateway_message` for Discord, `accept_message` for Feishu) (`backfill::land_taken`): an archived session takes nothing, the session's own posts are skipped by its mark, and the message is stored. `arm_follow_trigger` then cancel-then-creates the session's one persisted wake: a 10-second quiet delay from the newest message, capped 300 seconds from the chain's first message. The wake carries no message ids; the messages it batches are stored already, so a silent round stays a legal outcome outside the audit.
- **Read before reply** — `reply::assert_fresh` refuses the reply with 412 (`stale_thread`) while the reply's thread holds an eligible message above the session's read point for that thread that is not yet stored, or is stored and no round has claimed. A channel listener names its thread with `--thread`; a `--thread` that differs from the thread the session answers is refused (422).
- **Reply** — `post_reply` posts the text exactly as written, after `assert_no_file_server_links` refuses the whole reply with a 422 naming the link and the `charliebot publish` command that fixes it when the text still links a file-server URL (any host or port; the mount path segment is the only marker), names the application-route URLs on the server port for the operator (`application_route_links`), splits the text at the platform's per-message limit (`chunk_text`), posts chunk by chunk through `post_with_retry` (two retries, 1 s then 4 s, before a 502), persists the platform's reply event, and clears the ack of the newest summon the session's running turn received.
- **Turn end** — the `thread-reply` entry checks whether the turn answered its newest summon. A first miss blocks the same turn and sends its reason through the session; a second miss posts the no-reply notice and records its marker only after delivery succeeds. A failed or quota-ended turn skips the hook list and uses `audit_failed_turn` to keep the existing nudge and notice path.
- **Crash replay** — the master queue derives whether a block's continuation ran from the turn event log. It replays a block whose continuation did not run and reruns the hook list after the continuation. `backfill_lost_summons` reports summons that no finished turn received and no backfill marked; it does not rerun completed turn checks.
- **Reconnect** — `backfill_on_connect` runs on every (re)connection: each thread listener catches up from its read point, and each channel listener from its history (its top-level posts, and the threads inside the 7-day window). An archived session is skipped at connect. A reopened session catches its listened places up after the reopen (`ListenerPlatform::session_reopened`).
- **Own posts** — a reply records its post before it is sent or as it is sent (`own_post::record_post`, into `listeners/<platform>/posted/<key>.json`), and the echo is matched to it by `own_post_session`. Discord records the nonce before the send, since its live echo carries the nonce and not yet the message id; Feishu records the message id after the reply returns. A message with no record is a colleague's and is taken.
- **Client base** — a client built from the features reads its base through `api_base_of` (`rust/crates/features/discord/src/api_base.rs`, `rust/crates/features/feishu/src/api_base.rs`). A test home inserts its fake endpoint as `ApiEndpoint`, as Slack's `slack_client.rs` does, because the reopen catch-up builds its client from the features.

---

## The adapter contract

A platform describes itself to the core with one `ThreadPlatform` value and one `ThreadAdapter` implementation; the core reads everything it needs off the two. The Slack values below are the `SLACK` constant in `rust/crates/features/slack/src/thread_contract.rs`, and the Discord values are the `DISCORD` constant in `rust/crates/features/discord/src/thread_contract.rs`. `ThreadMessage` is the shape both sides exchange for one thread message: `id` is the platform's message id (a Slack ts, a Discord snowflake), `user` its author (None when the platform names none), and `text` its text (empty when the platform names none).

### `ThreadPlatform` fields

| Field | Meaning | Slack | Discord | Feishu |
|-------|---------|-------|---------|--------|
| `name` | Summon event-block key and prefix of every persisted marker; the derived keys spell themselves from it | `slack` | `discord` | `feishu` |
| `display_name` | Human-facing platform name in prompts, notices, and logs | `Slack` | `Discord` | `Feishu` |
| `reply_event_type` | Wire type of the persisted reply event | `SLACK_REPLY` (`slack_reply`) | `DISCORD_REPLY` (`discord_reply`) | `FEISHU_REPLY` (`feishu_reply`) |
| `reply_command` | The reply command the thread reply contract states; the turn-end check reads it to recognize the older full-prompt contract | `charliebot slack reply` | `charliebot discord reply` | `charliebot feishu reply` |
| `max_post_chars` | Per-message limit `chunk_text` splits at | `40000` | `2000` | `30000` |
| `scope_doc` | The platform's scope doc under prompts/ (what personal information may enter its threads): read fresh into the session's thread reply contract. The host file `$CHARLIEBOT_HOME/prompts/<scope_doc>`, when it exists, replaces the repo's; its absence alone falls back to the repo file | `slack_reply_scope.md` | `discord_reply_scope.md` | `feishu_reply_scope.md` |
| `follow_trigger_prefix` | Trigger-label prefix identifying the session's armed follow record | `slack-thread-follow` | `discord-thread-follow` | `feishu-thread-follow` |
| `id_key` | Maps one message id to its ordering key | `str` (dotted ts strings sort as strings) | `snowflake_key` (snowflakes sort as integers) | `TimeThenId` (the `<create_time ms>-<om_id>` composite sorts by milliseconds, then by `om_id`) |
| `origin_field` | Field holding the thread origin in the platform's registered session metadata slot | `slack_origin` | `discord_origin` | `feishu_origin` |
| `watermark_field` | Field holding the newest consumed message id in the platform's registered session metadata slot | `slack_watermark_ts` | `discord_watermark_id` | `feishu_watermark_id` |
| `id_label` | Key naming a message id in readbacks and refusals (the 412 payload's per-message key) | `ts` | `id` | `id` |
| `mention_key` | Summon-block key of the mention message; a block without it carries no ack to clear | `mention_ts` | `mention_id` | `mention_id` |
| `block_keys` | Summon-block keys the failed-turn recovery nudge copies from the summon | `channel_id`, `thread_ts`, `mention_ts` | `guild_id`, `channel_id`, `thread_id`, `mention_id` | `chat_id`, `root_id`, `mention_id` |
| `summon_line` | The whole summon input: one fixed line naming the platform and the event; the turn-end check reads it to recognize the current contract | `Slack 线程召唤` | `Discord 线程召唤` | `飞书 线程召唤` |

Two marker keys derive from `name` and so carry no field of their own: `notice_key` names the marker payload that the turn-end notice delivery and boot backfill read, and `backfill_key` names the lost-summon marker payload. `ack_event_type` is a field beside `reply_event_type`: it names the ack record's wire type (`slack_ack`, `discord_ack`), whose name `charliebot_core::event_types` owns.

### `ThreadAdapter` methods

| Method | What the core uses it for | Slack (`SlackThreadAdapter`) | Discord (`DiscordThreadAdapter`) | Feishu (`FeishuThreadAdapter`) |
|--------|---------------------------|------------------------------|----------------------------------|--------------------------------|
| `post(address, text)` | `post_with_retry` posts every reply chunk and every notice through it | `SlackClient.post_message` (`chat.postMessage` with `thread_ts`) | `DiscordClient.create_message_with_post_key` on the thread (a JSON body) | `FeishuClient.reply_in_thread` on the root message, with a uuid derived from the post key |
| `add_ack(block)` | Lights the summon ack when the summon round fires | `reactions.add` of `eyes` (`_ACCEPTANCE_REACTION`) on the mention ts | `add_reaction` of `👀` (`_ACCEPTANCE_EMOJI`) on the mention id | `add_reaction` of `OnIt` (`ACK_EMOJI`) on the mention message id |
| `remove_ack(block)` | Closes the summon ack when a reply, notice, or lost-summon report answers it | `reactions.remove`; a `no_reaction` error is the end state, so the clear is idempotent | `remove_own_reaction` of `👀` | lists the message's reactions and deletes the one whose operator is the app |
| `read_eligible(origin, cfg)` | The eligible thread read behind the freshness gate, the ack check, and the reconnect backfill | one `conversations.replies` call; keeps human messages from allowed users and colleagues that carry no subtype, the `file_share` subtype, or the `thread_broadcast` subtype, and no `bot_id` | `get_messages` paged oldest-first, 100 per call from id `0` until a short page; keeps human-authored, non-webhook messages of type 0 or 19 from allowed users | the thread's message list, paged oldest-first; `thread_message` marks every non-deleted human message eligible |
| `address_of(origin)` | Builds the address dict `post` accepts | `{"channel_id", "thread_ts"}` from the `SlackOrigin` | `{"guild_id", "thread_id"}` from the `DiscordOrigin` | `{"chat_id", "root_id"}`, plus `thread_id` once the origin holds it, from the `FeishuOrigin` |
| `log_fields(address)` | Log fields naming the thread on every core log line | `channel`, `thread_ts` | `guild`, `thread` | `chat`, `thread` (the thread id, else the root id) |

### What a platform module owns outside the adapter

The adapter is not the whole platform module. Each platform also owns:

- **The connection loop.** Slack: `run_listener` in `rust/crates/features/slack/src/slack_listener.rs` — a Socket Mode websocket whose backoff doubles from 1 s to 30 s. Discord: `run_listener` in `rust/crates/features/discord/src/discord_listener.rs` — a gateway websocket with identify and heartbeat, the stop close codes in `STOP_CLOSE_CODES` (retrying cannot fix them), and a `preflight` that refuses to start without the Message Content intent.
- **Event parsing and drop rules.** Slack: `handle_app_mention` (summons: type `app_mention`, sender on the allowed user list, or a configured colleague through the admission check) and `listener_intake::handle_message` (follows). Its order: a subtype that `is_new_message_subtype` rejects ends first; the predicate accepts a plain message, `file_share`, `thread_broadcast` or `bot_message`. The place comes next, before any step that can fail on the team: with the envelope's top-level `team_id`, the thread's listener file, then the channel's; with no `team_id`, the channel's and the exact thread's listener files are checked first. A message in a place no session listens to ends silently, with no failure DM. A listened place without a `team_id` fails with the owner DM (`Slack event envelope has no team_id`). A roster-gated thread (one an `@` opened) takes only allowed users and colleagues, a colleague through the admission check, and drops a bot post; any other place takes every sender except the session's own posts. An archived session takes nothing. Discord: `handle_message_create` — the DM notice (`_DM_NOTICE`, a DM binds no guild thread) first. A guild message then reaches the listener path (`listener_intake::accept_gateway_message`): a listened channel or thread takes it, and an `@` in a listened place is taken as a mention. A message no listened place takes runs the summon guard chain over the human sender, the message type, the allowed author and the channel type (a mention already in a thread binds that thread; a channel mention starts a thread named from the stripped mention content, `_thread_name`).
- **The session-id namespace.** The namespaces and the uuid5 derivation live once in `rust/crates/features/chat_threads/src/summon.rs` (`SLACK_NAMESPACE`, `DISCORD_NAMESPACE`, `namespaced_uuid`). Slack's `summon_session_id(team_id, channel_id, thread_ts)` in `rust/crates/features/slack/src/slack_listener.rs` and Discord's `summon_session_id(guild_id, thread_id)` in `rust/crates/features/discord/src/discord_listener.rs` key it with the thread's coordinates. Slack's `team_id` for an app_mention and for a thread message is the Socket Mode envelope's top-level `team_id`, the workspace Slack documents for every event. An inner event may carry no team field, so the intake never reads the inner `team`.
- **The session label.** Slack: `Slack #<channel name>`, resolved once in `handle_app_mention` (channel id when the name lookup fails); Discord: `Discord #<parent channel name>`, resolved in `handle_message_create`.
- **The origin model and its metadata fields.** `SlackOrigin` (`team_id`, `channel_id`, `thread_ts`) lives in `rust/crates/features/slack/src/metadata.rs`; `DiscordOrigin` (`guild_id`, `parent_channel_id`, `thread_id`) lives in `rust/crates/features/discord/src/metadata.rs`. Each package registers its session fields as a `MetadataSlot` from its `register()` (`rust/crates/infra/core/src/metadata_slot.rs`); create requests carry those keys as registered extras.
- **The summon block keys.** The platform decides them (`block_keys` in the table above): the Slack block is built in `handle_app_mention`, the Discord block in `handle_message_create`.
- **The summon line and the thread reply contract.** The summon input is the platform's one `summon_line` (`Slack 线程召唤`, `Discord 线程召唤`); the rules live once in the session's managed instructions. Each platform's turn contribution (`rust/crates/features/slack/src/turn_contribution.rs`, `rust/crates/features/discord/src/turn_contribution.rs`) builds the contract with `thread_entry.thread_reply_contract`: its own platform part (`ThreadPlatform.platform_line` plus the read, summon, and ack rules; Slack's part carries the session's `slack_origin` channel id and thread ts rather than a summon link) followed by the platform's scope doc (`slack_reply_scope.md`, `discord_reply_scope.md`, the rules on what personal information may enter that platform's threads), the PII red line, and the reply-format contract, each read fresh on every build. The scope doc is `$CHARLIEBOT_HOME/prompts/<scope_doc>` when the host has that file, else the repo's `prompts/<scope_doc>`; the red line and the reply format always come from the repo. A host file that exists but cannot be read, or is not UTF-8, fails the build and names its path. The Discord read command flags the pending summon with `summon: true`; Slack's contract states that the summon is the newest bot mention in the thread.
- **The follow wake label.** `follow_wake_label` in `rust/crates/features/chat_threads/src/thread_base.rs` returns the platform's prefix (`slack-thread-follow`, `discord-thread-follow`). The trigger carries no floor: the messages it batches are stored as inputs already. It carries no link and no rule text — the thread reply contract in the session's managed instructions states how the wake reads the thread and replies.
- **The server start and stop.** Each platform's `service.rs` (`rust/crates/features/slack/src/service.rs`, `rust/crates/features/discord/src/service.rs`) defines the `start`/`stop` pair: the listener task plus the boot-backfill task, started when the platform's credentials and allowed users are set and cancelled on shutdown. The lifespan runs every registered service through the registry's lifespan (`rust/crates/runtime/registry/src/lifespan.rs`; `rust/crates/app/packages/src/entry.rs` lists the packages).
- **The turn-end check.** The shared `thread-reply` name is one entry in `hooks/turn_end.json`. Each platform contribution answers it in process with its own `ThreadPlatform` (`run_turn_end_check`), and supplies its notice delivery and the failure or quota recovery path.
- **The CLI and the internal endpoints.** Slack, Discord and Feishu reply commands accept `--thread MESSAGE_ID` for a whole-channel or whole-group listener; the shared reply target resolves it through the listener file. Slack uses `POST /api/internal/slack/reply`; Discord and Feishu use `POST /api/internal/discord/reply` and `/api/internal/feishu/reply` through their CLI modules and platform adapters.
- **The reply event type and its session-view row.** `SLACK_REPLY` lives in `rust/crates/features/slack/src/event_types.rs` and `DISCORD_REPLY` in `rust/crates/features/discord/src/event_types.rs`; each platform's turn contribution returns its renderer from `event_renderers`, and the chat aggregator (`rust/crates/runtime/store/src/aggregator.rs`) merges them into its render table ("Posted to Slack: ..." / "Posted to Discord: ...").

---

## Feishu

The Feishu package (`rust/crates/features/feishu`) fills the same contract. Its own parts are:

- **The connection loop.** `run_listener` in `rust/crates/features/feishu/src/listener.rs` reads the bot's identity once for the service start — a `preflight` that stops with one error when the app has no bot capability (Feishu code 11205), which only the developer console fixes — then opens the long connection that `POST /callback/ws/endpoint` returns, pings at the interval Feishu sets, and reconnects with backoff from 1 s to 30 s. Each event is acknowledged before it is handled, because Feishu redelivers an event it does not see acknowledged within three seconds. The protobuf frame codec is `rust/crates/features/feishu/src/frame.rs`.
- **Event parsing and drop rules.** `classify` in `rust/crates/features/feishu/src/event.rs` reads `im.message.receive_v1`. A summon is a group message that mentions the bot and comes from a human. A follow is a human's message in a thread of a group. Every other event is dropped, and the drop reason is logged at debug level.
- **The group admission rule.** `chat_has_owner` in `rust/crates/features/feishu/src/owners.rs` decides whether a group has an owner: a person listed in `feishu.allowed_users` is a member of it. `route_inbound` in `adapter.rs` calls it for a summon that no listened place takes, before `accept_summon`; a message a listened place takes skips it. `post` in `adapter.rs` calls it before every reply. Each call reads the group's member list fresh, through every page, and keeps nothing. A failed member-list read fails the event or the reply.
- **The session-id namespace and label.** `summon_session_id(tenant_key, chat_id, root)` in `rust/crates/features/feishu/src/adapter.rs` keys the uuid5 under `FEISHU_NAMESPACE` from `rust/crates/features/chat_threads/src/summon.rs`. The root is the message's `root_id` when the message sits in a thread, and the summon message's own id otherwise. The session label is `飞书 · <chat_id>`.
- **The origin model.** `FeishuOrigin` (`tenant_key`, `chat_id`, `root_id`, and an optional `thread_id`) lives in `rust/crates/features/feishu/src/metadata.rs`, with its slot validator. Feishu creates the thread on the bot's first reply, so `thread_id` is recorded after that reply.
- **Message ids.** A Feishu message id is the composite `<create_time ms>-<om_id>`. Only the adapter builds and splits it, and `IdOrdering::TimeThenId` orders it.
- **The summon block, line, and contract.** The block carries `chat_id`, `root_id`, and `mention_id`. The summon input is `飞书 线程召唤`. `FeishuTurnContribution` in `rust/crates/features/feishu/src/turn_contribution.rs` builds the contract from `rust/crates/features/feishu/src/thread_contract.rs`.
- **The service gate.** `FeishuService` in `rust/crates/features/feishu/src/service.rs` starts the listener and the boot backfill only when `feishu.app_id` and `feishu.app_secret` are set and `feishu.allowed_users` is not empty.
- **The CLI and the internal endpoints.** `charliebot feishu reply` accepts `--thread MESSAGE_ID` for a whole-group listener; `read`, `download`, and `check` (`rust/crates/features/feishu/src/cli.rs`) call `/api/internal/feishu/*` (`rust/crates/features/feishu/src/api.rs`). `download` writes the file into the session directory. `check` verifies the tenant token, the bot identity, the long-connection endpoint, and that `allowed_users` names at least one owner. `charliebot feishu request`, `consent-url`, and `exchange-code` are the user-token verbs, in `rust/crates/features/feishu/src/user_token.rs`.
- **The reply event type.** `FEISHU_REPLY` lives in `rust/crates/features/feishu/src/event_types.rs`. Its renderer writes "Posted to Feishu: ...".

## Feishu app setup

A Feishu bot is one app in the Feishu Open Platform console. Whichever way the app is created, it needs these settings:

- The bot capability (机器人) turned on.
- Events delivered by long connection (使用长连接接收事件), with the event `im.message.receive_v1` subscribed under app identity. The console calls this event 接收消息 v2.0.
- Five API scopes:
  - `im:message.group_msg` (a sensitive scope): every message that users post in the groups the bot is in. The mention summons and the follow of threads both depend on it, and reading a thread in a group requires it.
  - `im:message:readonly`: read thread messages, get one message, and download images and files.
  - `im:message:send_as_bot`: reply as the bot inside a thread.
  - `im:message.reactions:write_only`: add and delete the `OnIt` acknowledgement reaction.
  - `im:chat.members:read`: read a group's member list, which decides whether the group has an owner before a summon, a follow, or a reply.

Two ways create the app:

- **Custom app (自建应用).** In the console, create a custom app. Turn on the bot capability, set the event subscription to long connection, subscribe to `im.message.receive_v1`, and request the five scopes. Feishu accepts the long-connection setting only while a client holds a connection to the app, so start CharlieBot with the app's credentials before saving that setting.
- **One-click agent app.** Feishu's agent-integration guide (https://open.larkoffice.com/document/mcp_open_tools/integrating-agents-with-feishu/overview.md) creates the app from a link or a QR code. The link expires after ten minutes and works for one user. The preset covers the bot capability, long-connection delivery, `im.message.receive_v1`, and these messaging scopes: `im:message:readonly`, `im:message:send_as_bot`, `im:message.group_at_msg:readonly`, `im:message.p2p_msg:readonly`, and `im:resource`. The preset does not include `im:message.group_msg`, `im:message.reactions:write_only`, or `im:chat.members:read`, so add those three in the console. The guide does not describe the version approval step.

Every change to the bot capability, the event subscription, or the scopes is a new app version. The version takes effect only after an enterprise admin approves it. If you are not an admin of the organization, ask its admin to approve the version.

Then set up CharlieBot:

1. Put the app's values in `credentials.yaml` under `feishu:` as `app_id` and `app_secret`.
2. Add the bot to a group (the group's settings, then 群机器人, then 添加机器人).
3. List each owner in `config.yaml` under `feishu.allowed_users`, mapping the owner's Feishu open_id (the `ou_` id) to the person's name. A group is admitted when one of these people is a member of it, and then every human member of that group can summon the bot and follow its threads. A group with no listed member gets no reply. An empty map leaves the Feishu feature unconfigured.
4. Run `charliebot feishu check`. It exits 1 until every check passes.

## Adding a platform

A new platform repeats the shape Slack, Discord, and Feishu already fill. Work down this checklist in order; each step instantiates one item of the adapter contract above.

1. Describe the platform with one `ThreadPlatform` value — every field of the first table — built from the module's own constants, so each value keeps one home.
2. Implement `ThreadAdapter` over the platform's client, supplying every method of the second table against the same platform value.
3. Add the origin model to the platform's `metadata.rs`: the origin type, the `origin_field` on `SessionMetadata` and `CreateSessionRequest`, and the `watermark_field` on `SessionMetadata`; register the fields as a `MetadataSlot` from the package's `register()` (`rust/crates/infra/core/src/metadata_slot.rs`).
4. Write the event parsing and drop rules: the summon handler and the follow handler, with the eligibility rule shared between the follow guard and the adapter's readback (gate eligibility equals read eligibility, so nothing is demanded of an ack the session would never consume).
5. Write the connection loop (`run_listener`): connect, reconnect with backoff, and run the listener backfill (`backfill::catch_up_listened_threads` for the threads, then the platform's channel or group catch-up) on every (re)connection.
6. Pick the session-id namespace and `summon_session_id`, and resolve the session label once per accepted summon.
7. Write the summon line (`summon_line`), the contract's platform part, and the summon block keys; build the contract segment in the turn contribution with `thread_entry.thread_reply_contract` (the follow wake label comes from the shared `follow_wake_label`).
8. Register the service in the feature crate's `register` function (`registry.service(...)`) and write its `service.rs`: the listener task plus the boot-backfill task, behind the platform's credentials and allowed users.
9. Register the platform's `turn_kind`, notice delivery, and failed-turn recovery on its turn contribution. The contribution answers `thread-reply` with its `ThreadPlatform` (`turn_end_check_names` and `run_turn_end_check`); the shared hook list already contains that name.
10. Add the CLI verbs and the internal endpoints for reply and ack (or the platform's read equivalent, as Discord's `read` is).
11. Add the reply event type constant in the package's own `event_types.rs` and return its session-view renderer from the same contribution's `event_renderers`.
12. Add the tests. The shared core is already covered platform-neutrally by the synthetic platform in `rust/crates/features/chat_threads/src/thread_entry/tests.rs` ("fakechat", an integer id sort that is not the string sort); the platform's own tests mirror `rust/crates/features/discord/src/discord_listener_tests.rs`.

---

## Telegram mapping

This section is design only: no Telegram code exists in the repository. Every point below states what the Bot API documentation (https://core.telegram.org/bots/api) specifies; re-check each against it before building.

- **Thread.** A forum topic in a supergroup with topics enabled (`message_thread_id`), or a reply chain in a plain group (its root message id). The session id derives from the chat id plus the thread id, in the pattern of the two `summon_session_id` functions above.
- **Message ids.** Integers unique per chat, so `id_key=int` — the Discord row's ordering, not Slack's string sort.
- **Summon.** A `mention` entity naming the bot's username, or a reply to one of the bot's messages.
- **Ack.** `setMessageReaction` with 👀 (Bot API 7.0 and later) — the same lit-at-summon, cleared-when-answered contract both adapters implement.
- **Post.** `sendMessage` with `message_thread_id`; 4096 characters per message sets `max_post_chars` for `chunk_text`.
- **Linked pages.** The round publishes each page with `charliebot publish` and writes the printed URL into the reply; the reply path posts the text as written and refuses a CharlieBot file-server link with 422, as on Slack and Discord. The adapter needs no file upload (`sendDocument`).
- **Reading the thread.** The Bot API has no history read, so `read_eligible` needs a local store of the messages the bot received, kept per followed thread. This is the main divergence from Slack and Discord, whose adapters read the platform's history API.
- **Follow visibility.** With privacy mode on (the default), a bot in a group receives only messages that mention it, reply to it, or are commands (https://core.telegram.org/bots/features#privacy-mode). Following a thread needs privacy mode off or the bot as a group admin — the analog of Discord's Message Content intent, which `_preflight` refuses to start without.
- **Connection.** `getUpdates` long polling or a webhook, instead of the websocket both current listeners hold open.
