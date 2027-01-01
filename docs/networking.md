# Networking

CharlieBot serves plain HTTP on `server.host`, which defaults to `127.0.0.1`.

A deployment can use `tailscale serve` for TLS, remote access and the public name.

When configured, the access key from `credentials.yaml` (`charliebot.access_key`) is the app-layer credential for
CharlieBot requests. Clients send it in the `Authorization: Bearer` header. A logged-in browser also holds the `charliebot_access_key` cookie, whose
value is derived from the key and works only as that cookie, because a browser sends a cookie to every port of a host
name. Regular WebSockets use the configured key as the `token` query parameter. The server accepts clients
without an `Origin` and checks browser origins as described in [auth.rs](../rust/crates/app/server/src/auth.rs).
[Extension WebSockets](registry.md#websocket-routes) have a separate admission check.
