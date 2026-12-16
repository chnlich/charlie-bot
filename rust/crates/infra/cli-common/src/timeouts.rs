//! The CLI's own timeout bounds: one internal-API call, the version probe, and the connect-retry budget.
//! `git::SHA_TIMEOUT` bounds the git SHA read that the version-skew hint makes.

use std::time::Duration;

/// One internal-API request: local loopback, matching `CLI_CONNECT_TOTAL_TIMEOUT` to give headroom above
/// `ROUTER_TIMEOUT_SECONDS` under `control_lock` contention.
pub const HTTP_INTERNAL_API_TIMEOUT: Duration = Duration::from_secs(60);

/// Best-effort fetch of `/api/internal/version` on the CLI error path, bounded so a hung
/// server never stalls CLI error reporting.
pub const HTTP_VERSION_SKEW_TIMEOUT: Duration = Duration::from_secs(2);

/// Total budget for a CLI to retry a request whose connection never got established
/// (server down or restarting). Exponential backoff runs inside it.
pub const CLI_CONNECT_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

/// The server's limit for one web reply call (`POST /api/internal/web/reply` and its unread variant). Past the limit the
/// server answers with a timeout error, and the post it started runs to its end, so a retry finds the stored reply.
/// The value sits above the slowest post measured on the pre-fix code under four busy threads per core: a cold post
/// took 35.8 s and a warm post 16.2 s (`cold_then_warm_post_loaded` in `web_reply`'s `post_phase_measurement.rs`).
pub const WEB_REPLY_SERVER_LIMIT: Duration = Duration::from_secs(45);

/// The margin a web reply client waits past the server's limit, so that the server's answer arrives first.
pub const WEB_REPLY_CLIENT_MARGIN: Duration = Duration::from_secs(15);

/// One web reply call's client wait: the server limit plus the margin, so the client always waits longer than the server.
pub const WEB_REPLY_CLIENT_LIMIT: Duration =
  Duration::from_secs(WEB_REPLY_SERVER_LIMIT.as_secs() + WEB_REPLY_CLIENT_MARGIN.as_secs());
