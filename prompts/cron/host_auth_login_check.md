# Host-auth login check

Daily check of the browser logins that the `/host-auth` page serves; their rows come from `host_auth.browser_logins` in the host config.

A row's state comes from a fresh check of that row (`POST /api/host-auth/rows/{id}/check`). A login row (`kind` `login`) takes `?link_probe=true`: the route then probes for an approval link only if the fresh check leaves the login in `needs_user`. A failed link match marks the row `broken`.

`GET /api/host-auth/status` lists row ids in `summary`. `needs_user` lists rows that need approval or renewal,
`broken` lists broken rows, and `due_for_renewal` lists the logins that still work but end inside the renew limit.
A login bound to an ssh host is not due inside that limit: while its host accepts connections it cannot be renewed.

## Contract and Boundaries

- Keep one trigger watching every `needs_user` row and every `due_for_renewal` row (`charliebot session trigger --watch login:<a> login:<b> ... --max-wait 604800 --message "<what the logins unblock, in the user's language>"`), replacing it when the set of rows changes and registering it again when it ends while rows still ask. The user's ask for a row derives from the open watches, so file no Waiting on you item for a login; a host with no `browser_logins` rows holds no watch. The `--message` says what the logins unblock and needs no hours: a due login's ask context already names its end and the time left.
- A login on demand (`on_demand`) is outside this watch: `needs_user` and `due_for_renewal` leave it out, and a session that needs it watches it itself.
- A `broken` row is a defect in its `host_auth.browser_logins` entry: repair it as an agent and keep it out of `Waiting on you`.
- Read `rows` for hosts whose `state` is `unreachable`. No summary list includes them. Investigate them as an agent and make no login ask.
- Post no chat reply; the user learns the result only through the derived login asks and, with `host_auth.enable_slack_dm` on, one server direct message per login.
- Never approve a login. Only the check route’s link probe may start a login or mint a device code. Never expose a device code, a token, or an approval URL that carries a code.
- Do not print values from the host config, which holds secrets. Leave `charlie-bot` and the server untouched. Send no direct or external messages.

## Expected Outputs
- (none)
