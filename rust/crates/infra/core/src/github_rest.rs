//! GitHub's addresses and REST API: the web host, the API base, the media types and headers that
//! each call sends, the rate-limit headers of a reply, the pull-request and issue-comment request
//! paths, and where a pull-request reply holds its head commit. The GitHub feature, the Slack
//! auto-reply reader, the landing and the lookup-run guard all read them from here.

use std::fmt::Display;

/// The GitHub web host, as `origin` URLs, links and `gh --hostname` name it.
pub const WEB_HOST: &str = "github.com";

/// The base of a GitHub web page, on `WEB_HOST`, with its trailing slash.
pub const WEB_BASE: &str = "https://github.com/";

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

/// The `User-Agent` of every call that CharlieBot's own HTTP client sends to GitHub. GitHub refuses a REST call that
/// sends none. A call through the `gh` CLI carries `gh`'s own.
pub const USER_AGENT: &str = "charliebot";

/// The request path of a repository's pull requests, which a call lists or creates. `repo` is
/// `owner/name`.
pub fn pulls_path(repo: &str) -> String {
  format!("repos/{repo}/pulls")
}

/// The request path of one pull request of `repo`.
pub fn pull_path(repo: &str, number: impl Display) -> String {
  format!("repos/{repo}/pulls/{number}")
}

/// The request path of the comments of one issue or pull request of `repo`.
pub fn issue_comments_path(repo: &str, number: impl Display) -> String {
  format!("repos/{repo}/issues/{number}/comments")
}

/// The JSON pointer to the head commit's full id in the reply of one pull request, and in each row
/// of a pull-request list.
pub const PULL_HEAD_SHA_POINTER: &str = "/head/sha";

/// The reply header that counts the requests left in the primary rate limit. A header name matches in any case.
pub const RATE_LIMIT_REMAINING_HEADER: &str = "x-ratelimit-remaining";

/// The reply header that states the epoch second at which the primary rate limit returns.
pub const RATE_LIMIT_RESET_HEADER: &str = "x-ratelimit-reset";
