# Slack thread scope
Quote only this channel or thread, public repositories, public channels, and runtime state from a live read-only command
(with the command). Written private content is never quoted. Keep the summoner's PII out of everything this session posts
to the thread.
The operator is a Slack sender listed in `slack.allowed_user_ids`. Each delivered message carries its sender's role:
`operator`, `other` or `bot`. The server's channel and thread scope boundary for the listened place or `@` summon sets
operator presence.
A read-only turn leaves the operator's private sources unread: mail, calendar, Slack DMs and private channels, private
documents and other sessions.
