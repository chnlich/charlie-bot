//! The GitHub REST API: its base, the media types and headers that each call sends, and the rate-limit headers of a
//! reply. The GitHub feature, the Slack auto-reply reader and the landing all read them from here.

/// The GitHub REST API base, with its trailing slash. A caller appends the request path to it, and a caller that reads
/// an API URL strips it to get the path.
pub const API_BASE: &str = "https://api.github.com/";

/// The `Accept` media type of a JSON response.
pub const ACCEPT_JSON: &str = "application/vnd.github+json";

/// The `Accept` media type of a file's raw body.
pub const ACCEPT_RAW: &str = "application/vnd.github.raw+json";

/// The header that names the REST API version a call reads.
pub const API_VERSION_HEADER: &str = "X-GitHub-Api-Version";

/// The REST API version that every call requests.
pub const API_VERSION: &str = "2022-11-28";

/// The reply header that counts the requests left in the primary rate limit. A header name matches in any case.
pub const RATE_LIMIT_REMAINING_HEADER: &str = "x-ratelimit-remaining";

/// The reply header that states the epoch second at which the primary rate limit returns.
pub const RATE_LIMIT_RESET_HEADER: &str = "x-ratelimit-reset";
