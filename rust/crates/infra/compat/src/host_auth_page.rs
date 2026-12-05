//! The path of the host-auth page, the standing page where the user approves each host's ssh login. The host-auth
//! feature serves it. The cron gate and the Slack approval message link to it, and a crate that does not depend on the
//! host-auth feature takes the path from here.

/// The host-auth page's path. `GET` serves the page, and each link to the page names this path.
pub const PAGE_PATH: &str = "/host-auth";

/// The fragment prefix that names one login row of the page: `/host-auth#login:<name>` opens the row of login `<name>`.
pub const LOGIN_FRAGMENT_PREFIX: &str = "login:";

/// The link to the row of the login named `name`.
pub fn login_row_link(name: &str) -> String {
  format!("{PAGE_PATH}#{LOGIN_FRAGMENT_PREFIX}{name}")
}
