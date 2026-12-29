//! The file-link checks of a thread reply: the refusal of a file-server link the place's members can read
//! (`assert_no_file_server_links`), the cold-read hold of a page a kept link names (`assert_linked_pages_read`), and the
//! application-route links the readback names (`application_route_links`).

use axum::http::StatusCode;
use charliebot_compat::file_urls::{self, FileLink, FileLinkForm, ScanContext};
use charliebot_services::FeatureContext;
use charliebot_services::page_gate;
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
  // The operator's own direct-message place reads as operator-and-bot without a member read the platform may not
  // allow; every other place asks the adapter.
  let audience = if findings.iter().any(|finding| finding.form == FileLinkForm::Canonical) {
    if adapter.is_operator_dm(address).await? {
      LinkAudience::OperatorAndBot
    } else {
      adapter.link_audience(address).await?
    }
  } else {
    LinkAudience::OperatorAndBot
  };
  refuse_findings(&findings, &audience)
}

/// The same check for a reply whose operator-DM place is not open yet: the audience is the operator and the bot, so the
/// check needs no address, and it runs before anything posts.
pub(super) fn assert_operator_dm_links(
  text: &str,
  scan_context: &ScanContext,
) -> Result<(), ThreadReplyError> {
  let findings =
    file_urls::scan_file_links(text, Some(scan_context)).map_err(ThreadReplyError::failure)?;
  refuse_findings(&findings, &LinkAudience::OperatorAndBot)
}

/// Refuse the reply when a file-server link of `text` names a page that fails the page gate or that no cold read has
/// read. It runs after the link
/// check, so a file-server link that reaches it is in a place that only the operator and the bot read.
pub(super) async fn assert_linked_pages_read(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  scan_context: &ScanContext,
) -> Result<(), ThreadReplyError> {
  let findings =
    file_urls::scan_file_links(text, Some(scan_context)).map_err(ThreadReplyError::failure)?;
  let pages = findings
    .iter()
    .filter(|finding| finding.form == FileLinkForm::Canonical)
    .map(|finding| finding.path.clone().expect("a canonical link names a path"))
    .collect::<Vec<_>>();
  if !pages.is_empty() {
    let gate = features.hooks.page_gate_runner().map_err(ThreadReplyError::failure)?;
    let chrome_bin =
      features.config.get().map_err(ThreadReplyError::failure)?.headless_chrome_bin.clone();
    let broken =
      tokio::task::spawn_blocking(move || page_gate::refusal(gate, &chrome_bin, true, &pages))
        .await
        .map_err(ThreadReplyError::failure)?
        .map_err(ThreadReplyError::failure)?;
    if let Some(reason) = broken {
      return Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason));
    }
  }
  let taste = features.hooks.taste_hooks().map_err(ThreadReplyError::failure)?;
  for finding in findings.iter().filter(|finding| finding.form == FileLinkForm::Canonical) {
    let page = finding.path.as_ref().expect("a canonical link names a path");
    let held = taste
      .check_unread_page(
        Some(features.store.as_ref()),
        &scan_context.charliebot_home,
        Some(session_id),
        page,
      )
      .map_err(ThreadReplyError::failure)?;
    if let Some(reason) = held {
      return Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason));
    }
  }
  Ok(())
}

fn refuse_findings(findings: &[FileLink], audience: &LinkAudience) -> Result<(), ThreadReplyError> {
  for finding in findings {
    let link = &finding.link;
    if finding.form == FileLinkForm::Canonical
      && let LinkAudience::Unverified(reason) = audience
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

/// `text` with each artifact-page link of this server stamped to answer to `session`. A section the link names moves
/// into the stamp, in the form `stampViewingSessionFragment` (web/static/js/artifact-link.js) states.
pub(super) fn stamp_pages(text: &str, public_url: Option<&str>, session: &str) -> String {
  use std::sync::LazyLock;

  use regex::{Captures, Regex};

  // Fullwidth punctuation ends a URL: Chinese text follows a link with no space, and a section name must stop there.
  static URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"https?://[^\s<>"'|()\[\]。，、；：！？（）「」]+"#).expect("valid message URL")
  });
  let Some(public) = public_url else {
    return text.to_owned();
  };
  let prefix = format!("{}{}", public.trim_end_matches('/'), file_urls::FILE_SERVER_ROOT_URL);
  URL
    .replace_all(text, |found: &Captures<'_>| {
      let url = &found[0];
      let link = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
      let (base, fragment) = link.split_once('#').unwrap_or((link, ""));
      let path = base.split('?').next().unwrap_or_default();
      if let Some(relative) = path.strip_prefix(&prefix)
        && let Some((_, name)) = relative.rsplit_once("/artifacts/")
        && !name.contains('/')
        && name.ends_with(".html")
      {
        let section = match fragment.strip_prefix("cbsession=") {
          Some(stamp) => stamp
            .split('&')
            .find_map(|part| part.strip_prefix("section="))
            .unwrap_or_default()
            .to_owned(),
          None => fragment.replace('&', "%26").replace('+', "%2B"),
        };
        let section = if section.is_empty() { section } else { format!("&section={section}") };
        format!("{base}#cbsession={session}{section}{}", &url[link.len()..])
      } else {
        url.to_owned()
      }
    })
    .into_owned()
}
