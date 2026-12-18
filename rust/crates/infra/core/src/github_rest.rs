//! The GitHub REST API base. The GitHub feature, the Slack auto-reply reader and the landing all read it from here.

/// The GitHub REST API base, with its trailing slash. A caller appends the request path to it, and a caller that reads
/// an API URL strips it to get the path.
pub const API_BASE: &str = "https://api.github.com/";
