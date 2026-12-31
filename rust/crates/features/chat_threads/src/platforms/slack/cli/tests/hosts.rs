//! The hosts `slack request` and `slack download` send a token to.

use super::*;

#[test]
fn a_url_outside_the_hosts_is_refused_before_the_credentials_file_is_read() {
  let home = tempfile::tempdir().unwrap();
  let hosts = Hosts::https(&token::HOSTS);
  for kind in ["user", "bot"] {
    for url in [
      "https://evil.example/api/conversations.history",
      "http://slack.com/api/auth.test",
      "https://slack.com:443/api/auth.test",
      "https://slack.com.evil.example/api/auth.test",
      "https://evilslack.com/api/auth.test",
      "https://slack.com@evil.example/",
    ] {
      let error = run_request_at(home.path(), &arguments(url, kind), false, hosts).unwrap_err();
      assert_eq!(error.code, 2, "{kind} {url}");
      assert!(error_text(&error).contains("only to an https URL"), "{kind} {url}");
    }
  }
  let (_dir, path) = output_path();
  let download = download_args("https://evil.example/files-pri/T-F/image.png", &path, "user");
  let error = run_download_at(home.path(), &download).unwrap_err();
  assert!(error_text(&error).contains("not a Slack file URL"), "{}", error_text(&error));
}

#[test]
fn the_web_api_and_mcp_urls_are_admitted() {
  let hosts = Hosts::https(&token::HOSTS);
  for url in ["https://slack.com/api/chat.postMessage", token::MCP_URL] {
    assert!(arguments(url, "bot").request.prepare(hosts).is_ok(), "{url}");
  }
}
