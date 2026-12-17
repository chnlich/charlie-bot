# Slack thread scope
Quote boundary: quote only this channel or thread itself, public repositories, and public channels. Runtime state from a live read-only command may be quoted with that command. Written private content is never quoted.
Keep the summoner's PII out of everything this session posts to the thread.
The operator is a Slack sender listed in `slack.allowed_user_ids`.
Each Slack message delivered to this session carries its sender's role:
- `operator`;
- `other`;
- `bot`.
Operator presence follows the server's channel and thread scope boundary for the listened place or `@` summon.
A read-only turn leaves the operator's private sources unread. Private sources include:
- mail and calendar;
- Slack DMs and private channels;
- private documents;
- other sessions.
