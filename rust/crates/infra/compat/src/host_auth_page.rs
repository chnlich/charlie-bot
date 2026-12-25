//! The path of the host-auth page, the standing page where the user approves each host's ssh login. The host-auth
//! feature serves it. The cron gate and the Slack approval message link to it, and a crate that does not depend on the
//! host-auth feature takes the path from here.

/// The host-auth page's path. `GET` serves the page, and each link to the page names this path.
pub const PAGE_PATH: &str = "/host-auth";

/// The prefix of one login's row id, `login:<name>`. The page's row fragment (`/host-auth#login:<name>`) and the
/// session trigger's `--watch login:<name>` target are that id.
pub const LOGIN_ROW_PREFIX: &str = "login:";

/// The row id of the login named `name`.
pub fn login_row_id(name: &str) -> String {
  format!("{LOGIN_ROW_PREFIX}{name}")
}

/// The link to the row `id`.
pub fn row_link(id: &str) -> String {
  format!("{PAGE_PATH}#{id}")
}

/// The link to the row of the login named `name`.
pub fn login_row_link(name: &str) -> String {
  row_link(&login_row_id(name))
}

/// The fragment prefix that names one sudo request of the page: `/host-auth#sudo:<id>` opens the request `<id>`.
pub const SUDO_FRAGMENT_PREFIX: &str = "sudo:";

/// The link to the sudo request `id`.
pub fn sudo_request_link(id: &str) -> String {
  format!("{PAGE_PATH}#{SUDO_FRAGMENT_PREFIX}{id}")
}
