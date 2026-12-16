# Host-auth login check

Daily check of the browser logins that the `/host-auth` page serves. Their rows come from `host_auth.browser_logins` in the host config.

A row's state comes from a fresh check of that row (`POST /api/host-auth/rows/{id}/check`). `GET /api/host-auth/status` reports the states in `summary`: `needs_user` lists the ids of the rows that need the user's approval or renewal, and `broken` lists the ids of the broken rows.

## Contract and Boundaries

- The `Waiting on you` items of this session track the `needs_user` rows: keep one item for each such row, pointing to the `/host-auth` page of this CharlieBot server, and clear any browser-login item whose row no longer needs the user. A host with no `host_auth.browser_logins` rows has no items to keep.
- A `broken` row is a defect in its `host_auth.browser_logins` entry: keep it out of `Waiting on you`, and handle it as an agent repair.
- The run posts no chat reply. The user learns the result only through the `Waiting on you` items.
- Never approve or start a login, and never mint a device code.
- Never expose a device code, a token, or an approval URL that carries a code, in a message, an item, or a page.
- Do not print values from the host config, because the file holds secrets.
- Leave `charlie-bot` and the server untouched.
- Send no direct messages and no external messages.

## Expected Outputs
- (none)
