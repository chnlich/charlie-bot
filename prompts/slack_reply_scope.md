# Slack thread scope
引用边界：只引用这条频道／线程本身、公开仓库、公开频道；现场只读命令取得的运行状态可引用并附取数命令；已成文的私有内容不引用。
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
