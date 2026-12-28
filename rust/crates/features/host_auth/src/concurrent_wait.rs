//! The 409 answer to a login Start that the Okta login router refused because another authorization holds it.
//!
//! The answer names the work on this server that can hold the router now: a router row's Start that waits for approval,
//! and a router row's link probe. A router row is a login bound to an ssh host that is not in Tailscale's check mode. A
//! Start holds the router until its approval or the router's flow limit, and a link probe until its start timeout. The
//! answer gives the latest time each Start can end, and tells the user to click Start again from the original tab.

use axum::body::Body;
use axum::response::Response;
use charliebot_core::config::BrowserLoginConfig;
use charliebot_html::{EscapeContext, escape};
use http::{StatusCode, header};
use time::{Duration, OffsetDateTime};

use crate::browser_login::{self, Phase, START_TIMEOUT_SEC};
use crate::link_probe;
use crate::timestamps::{self, LocalFormat};

/// The login router's flow limit in seconds: it ends a waiting authorization this long after the authorization began.
const ROUTER_FLOW_LIMIT_SEC: i64 = 300;

/// The router's own opening sentence: its refusal of a Start while another authorization waits.
const ROUTER_REFUSAL: &str = "A previous Okta authorization is still waiting for browser confirmation, so the login router refused this Start.";
/// The sentence that names the places a hold can come from when this server runs no holder. The login router also
/// answers this way when one of its own steps fails, so the sentence says so.
const NO_HOLDER: &str = "No Start or link check of this server runs now, so the hold came from outside this server: \
  another session, a terminal, or another machine signed in as you. The login router also answers this way when one \
  of its own steps fails. Complete it where its link is shown, or wait up to 5 minutes. Then click Start on this row \
  again in your /host-auth tab, without reloading it.";
/// The lead of the holder list.
const HOLDERS_LEAD: &str = "This server runs work that can hold it now:";
/// The closing sentence of the holder list: the user returns to the original tab, with no button on this page.
const HOLDERS_CLOSE: &str =
  "Close this tab. In your /host-auth tab, click Start on this row again once that work has ended.";

/// One piece of work on this server that can hold the router.
#[derive(Debug, PartialEq)]
pub enum Holder {
  /// A Start of the row `label` that waits for approval, which ends by `ends_by` at the latest.
  Start { label: String, ends_by: OffsetDateTime },
  /// A link probe of the row `label`, which ends within its start timeout.
  LinkCheck { label: String },
}

/// `holders`: the work of the router rows on this server, in config order, except the row `clicked` whose Start was
/// refused. A row holds at most one of its two kinds of work at a time.
pub fn holders(
  logins: &[BrowserLoginConfig],
  tailscale_hosts: &[String],
  clicked: &str,
) -> Vec<Holder> {
  logins
    .iter()
    .filter(|login| login.name != clicked && is_router_row(login, tailscale_hosts))
    .filter_map(|login| {
      if let Some(attempt) =
        browser_login::live_attempt(&login.name).filter(|attempt| holds_router(attempt.phase))
      {
        return Some(Holder::Start {
          label: login.label.clone(),
          ends_by: latest_end(attempt.started_at),
        });
      }
      link_probe::is_running(&login.name).then(|| Holder::LinkCheck { label: login.label.clone() })
    })
    .collect()
}

/// The latest time a Start begun at `started_at` can hold the router: the flow limit after it, rounded up to the next
/// whole minute. The router starts its clock a moment after the Start, so the minute named is never before the release.
fn latest_end(started_at: OffsetDateTime) -> OffsetDateTime {
  let limit = started_at + Duration::seconds(ROUTER_FLOW_LIMIT_SEC);
  let into_minute = Duration::seconds(i64::from(limit.second()))
    + Duration::nanoseconds(i64::from(limit.nanosecond()));
  limit - into_minute + Duration::minutes(1)
}

/// Whether a login is a router row: bound to an ssh host, and the host is not in Tailscale's check mode. Such a login's
/// authorization runs through the login router. The check-mode host's login does not.
fn is_router_row(login: &BrowserLoginConfig, tailscale_hosts: &[String]) -> bool {
  login.host.as_ref().is_some_and(|host| !tailscale_hosts.contains(host))
}

/// Whether an attempt in `phase` holds the router: from its start until its approval, when the flow is still open.
fn holds_router(phase: Phase) -> bool {
  matches!(phase, Phase::Starting | Phase::WaitingForApproval)
}

/// The 409 response of a refused Start, with the holders that the refusal names.
pub fn response(holders: &[Holder]) -> Response {
  Response::builder()
    .status(StatusCode::CONFLICT)
    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    .body(Body::from(page(holders)))
    .expect("the conflict page builds")
}

/// The 409 body: the router's sentence, then the holders, or the sentence for a server that runs no holder.
fn page(holders: &[Holder]) -> String {
  let mut body = format!(
    "<!doctype html>\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<p>{ROUTER_REFUSAL}</p>\n"
  );
  if holders.is_empty() {
    body.push_str(&format!("<p>{NO_HOLDER}</p>\n"));
  } else {
    body.push_str(&format!("<p>{HOLDERS_LEAD}</p>\n<ul>\n"));
    for holder in holders {
      body.push_str(&format!("<li>{}</li>\n", holder_text(holder)));
    }
    body.push_str(&format!("</ul>\n<p>{HOLDERS_CLOSE}</p>\n"));
  }
  body
}

/// One holder as the list shows it: the row's label in quotes, with what the holder is and when it ends.
fn holder_text(holder: &Holder) -> String {
  match holder {
    Holder::Start { label, ends_by } => format!(
      "the Start of &quot;{}&quot;, waiting for approval until {} at the latest (approve it in that row to end it sooner)",
      escape(label, EscapeContext::Text),
      timestamps::local_text(*ends_by, LocalFormat::DateZone)
    ),
    Holder::LinkCheck { label } => format!(
      "the link check of &quot;{}&quot; (it ends within {START_TIMEOUT_SEC} seconds)",
      escape(label, EscapeContext::Text)
    ),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use time::macros::datetime;

  fn login(name: &str, host: Option<&str>) -> BrowserLoginConfig {
    BrowserLoginConfig {
      name: name.to_string(),
      label: format!("{name} label"),
      host: host.map(str::to_string),
      login_command: vec!["/bin/true".to_string()],
      approval_url_pattern: r"https://device\.example\S*".to_string(),
      readback_command: vec!["/bin/true".to_string()],
      use_pty: false,
      enter_after_pattern: None,
      user_code_pattern: None,
      input_prompt: None,
      lifetime_sec: None,
      on_demand: false,
      claude_config_dir: None,
    }
  }

  #[test]
  fn a_router_row_is_bound_to_a_host_that_is_not_in_check_mode() {
    let hosts = ["host3".to_string()];
    assert!(is_router_row(&login("router", Some("host1")), &hosts));
    assert!(!is_router_row(&login("check-mode", Some("host3")), &hosts));
    assert!(!is_router_row(&login("no-host", None), &hosts));
  }

  #[test]
  fn only_a_start_that_has_not_been_approved_holds_the_router() {
    assert!(holds_router(Phase::Starting));
    assert!(holds_router(Phase::WaitingForApproval));
    assert!(!holds_router(Phase::ReadingBack));
  }

  #[test]
  fn a_router_row_link_check_is_a_holder_and_a_clicked_row_is_not() {
    let logins = [login("router-one", Some("host1")), login("router-two", Some("host2"))];
    let probe = link_probe::claim("router-one").expect("the probe slot is free");
    assert_eq!(
      holders(&logins, &[], "router-two"),
      vec![Holder::LinkCheck { label: "router-one label".to_string() }]
    );
    assert!(holders(&logins, &[], "router-one").is_empty());
    drop(probe);
    assert!(holders(&logins, &[], "router-two").is_empty());
  }

  #[test]
  fn the_no_holder_body_carries_the_router_sentence_and_no_list() {
    let body = page(&[]);
    assert!(body.contains(ROUTER_REFUSAL));
    assert!(body.contains(NO_HOLDER));
    assert!(!body.contains("<li>"));
    assert!(!body.contains(HOLDERS_CLOSE));
  }

  #[test]
  fn the_latest_end_is_the_next_whole_minute_after_the_flow_limit() {
    assert_eq!(latest_end(datetime!(2026-12-04 12:37:20 UTC)), datetime!(2026-12-04 12:43:00 UTC));
    assert_eq!(latest_end(datetime!(2026-12-04 12:37:00 UTC)), datetime!(2026-12-04 12:43:00 UTC));
    assert_eq!(
      latest_end(datetime!(2026-12-04 12:38:00.5 UTC)),
      datetime!(2026-12-04 12:44:00 UTC)
    );
  }

  #[test]
  fn the_holder_body_lists_each_holder_with_its_latest_end_time_and_no_button() {
    let started = datetime!(2026-12-04 12:37:20 UTC);
    let holders = [
      Holder::Start {
        label: "host1 login router (Okta)".to_string(),
        ends_by: latest_end(started),
      },
      Holder::LinkCheck { label: "host2 login router (Okta)".to_string() },
    ];
    let body = page(&holders);
    let ends = timestamps::local_text(datetime!(2026-12-04 12:43:00 UTC), LocalFormat::DateZone);
    assert!(body.contains(&format!("until {ends} at the latest")), "{body}");
    assert_eq!(body.matches("<li>").count(), 2, "{body}");
    assert!(body.contains("the link check of &quot;host2 login router (Okta)&quot;"), "{body}");
    assert!(body.contains(HOLDERS_CLOSE), "{body}");
    assert!(
      !body.contains("<form") && !body.contains("<button") && !body.contains("<a "),
      "{body}"
    );
  }

  #[test]
  fn a_holder_label_is_escaped_as_text() {
    let holder = Holder::LinkCheck { label: "a <b> & c".to_string() };
    assert!(holder_text(&holder).contains("a &lt;b&gt; &amp; c"), "{}", holder_text(&holder));
  }
}
