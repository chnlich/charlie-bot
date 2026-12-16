//! The file-link checks of a thread reply: the refusal of a file-server link the place's members can read
//! (`assert_no_file_server_links`), and the application-route links the readback names (`application_route_links`,
//! `operator_only_note`).

use axum::http::StatusCode;
use charliebot_compat::file_urls::{self, FileLink, FileLinkForm, ScanContext};
use serde_json::Value;

use crate::thread_base::{LinkAudience, ThreadAdapter, ThreadReplyError};

/// Refuse the reply when `text` links a CharlieBot file-server URL that the place `address` names does not confine to
/// the operator and the bot, a file-server link to a file that does not exist, or a retired or local path that thread
/// readers cannot open (`assert_no_file_server_links`). The member read (`ThreadAdapter::link_audience`) runs once, and
/// only when the text carries a file-server URL. The first refused link is answered with 422; the detail names the reason,
/// and the `charliebot publish` command that replaces the link when the file exists.
pub async fn assert_no_file_server_links(
  adapter: &dyn ThreadAdapter,
  address: &Value,
  text: &str,
  scan_context: Option<&ScanContext>,
) -> Result<(), ThreadReplyError> {
  let findings =
    file_urls::scan_file_links(text, scan_context).map_err(ThreadReplyError::failure)?;
  let audience = if findings.iter().any(|finding| finding.form == FileLinkForm::Canonical) {
    adapter.link_audience(address).await?
  } else {
    LinkAudience::OperatorAndBot
  };
  for finding in &findings {
    let link = &finding.link;
    if finding.form == FileLinkForm::Canonical
      && let LinkAudience::Unverified(reason) = &audience
    {
      return Err(ThreadReplyError::refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
          "reply links a CharlieBot file-server URL, which the conversation's other readers cannot open; \
           {reason}: {link}. {}",
          publish_instruction(finding)
        ),
      ));
    }
    if finding.dead() {
      let detail = if finding.form == FileLinkForm::Canonical {
        format!("reply links a CharlieBot file that does not exist: {link}")
      } else {
        format!(
          "reply links a retired or local file path that thread readers cannot open: {link}. {}",
          publish_instruction(finding)
        )
      };
      return Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, detail));
    }
  }
  Ok(())
}

/// The refusal's instruction: the `charliebot publish` command for the link's page, whose printed URL replaces the link.
fn publish_instruction(finding: &FileLink) -> String {
  let publish_path =
    finding.path.as_ref().map_or_else(|| finding.link.clone(), |path| path.display().to_string());
  format!(
    "Publish the page with `charliebot publish {publish_path}` and write the URL the command prints into the reply"
  )
}

/// The application-route URLs on this server's `port` that the reply names, in first-appearance order, once each
/// (`application_route_links`).
pub fn application_route_links(text: &str, port: u16) -> Vec<String> {
  let mut routes: Vec<String> = Vec::new();
  for captures in file_urls::url_regex().captures_iter(text) {
    let Some(named_port) = captures.name("port") else {
      continue;
    };
    if file_urls::decimal_port(named_port.as_str()) == Some(u64::from(port))
      && !routes.iter().any(|r| r == &captures[0])
    {
      routes.push(captures[0].to_string());
    }
  }
  routes
}

/// The readback's one line naming the application-route links that reach the operator alone (`operator_only_note`).
pub fn operator_only_note(links: &[String]) -> Option<String> {
  if links.is_empty() {
    return None;
  }
  Some(format!(
    "Application-route links stay as written; the operator alone can open them: {}",
    links.join(", ")
  ))
}
