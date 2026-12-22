# Host-auth login check

Daily check of the browser logins that the `/host-auth` page serves; their rows come from `host_auth.browser_logins` in the host config.

A row's state comes from a fresh check of that row (`POST /api/host-auth/rows/{id}/check`); `GET /api/host-auth/status` reports the states in `summary`: `needs_user` lists the ids of the rows that need the user's approval or renewal, `broken` lists the ids of the broken rows.

## Contract and Boundaries

- Keep one trigger watching every `needs_user` row (`charliebot session trigger --watch login:<a> login:<b> ... --max-wait 604800 --message "<what the rows serve>"`), replacing it when the set of rows changes and registering it again when it ends while rows still need the user. The user's ask for a row derives from the open watches, so file no Waiting on you item for a login; a host with no `browser_logins` rows holds no watch.
- A `broken` row is a defect in its `host_auth.browser_logins` entry: repair it as an agent and keep it out of `Waiting on you`.
- Post no chat reply; the user learns the result only through the derived login asks.
- Never approve or start a login, and never mint a device code; never expose a device code, a token, or an approval URL that carries a code.
- Do not print values from the host config, which holds secrets. Leave `charlie-bot` and the server untouched. Send no direct or external messages.

## Expected Outputs
- (none)
