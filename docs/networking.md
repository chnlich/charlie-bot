# Networking

CharlieBot's server binds to `127.0.0.1` over plain HTTP.

TLS, remote access, and the public name are handled outside the app by `tailscale serve`.

The access key from `credentials.yaml` (`charliebot.access_key`) is the app-layer credential for
CharlieBot requests; it rides the `Authorization: Bearer` header. A logged-in browser also holds the `charliebot_access_key` cookie, whose
value is derived from the key and works only as that cookie, because a browser sends a cookie to every port of a host
name. A WebSocket carries the key as its `token` query parameter, and its `Origin` must be the server's own address.
