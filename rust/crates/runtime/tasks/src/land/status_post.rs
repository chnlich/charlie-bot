//! The `charliebot/screenshots` commit status that a landing writes on the commit it wrote to main once its screenshot
//! check passes. Only a landing on the CharlieBot repository writes it, the one repository whose status the gh gate
//! reads (`write_credential::status_route`).
//!
//! The write is one REST call with the token that `write_credential::write_token` chooses for the repository: the App's
//! where the App is installed, the host identity's where it is not. It does not run through `gh`: the agent's gh
//! wrapper refuses every agent write of a commit status, and the landing is not an agent call.

use std::time::Duration;

use anyhow::{Context as _, bail};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::github_rest;
use reqwest::{Client, header};
use serde_json::json;

use super::write_credential::{TokenCommands, write_token};

/// The commit status context that the screenshot check writes.
pub const SCREENSHOTS_CONTEXT: &str = "charliebot/screenshots";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes a success status for `sha` in `repo` (`owner/name`) to the GitHub API at `api_base`, with the token that
/// `commands` chooses for `repo`.
pub(super) async fn write_success(
  api_base: &str,
  commands: &TokenCommands,
  repo: &str,
  sha: &str,
) -> anyhow::Result<()> {
  let token = write_token(commands, repo).await?;
  post_success(api_base, &token, repo, sha).await
}

/// The line that a landing on the CharlieBot repository prints when the host sets no App token command. The landing
/// then writes no status, so GitHub has none for `sha`, and the line names the setting that governs the write.
pub fn unset_line(sha: &str) -> String {
  format!(
    "the {SCREENSHOTS_CONTEXT} status on {sha} was not written: github.app_token_command is unset on this host, so \
     GitHub has no status for the commit"
  )
}

/// The line that a landing on a GitHub repository other than the CharlieBot repository prints. No gate reads the status
/// there, so the landing writes none, and the line names the repository.
pub fn no_reader_line(sha: &str, repo: &str) -> String {
  format!(
    "the {SCREENSHOTS_CONTEXT} status on {sha} was not written: no gate reads it on {repo}, so the landing writes none"
  )
}

/// The POST of the success status. A per-call client, since a landing writes one status.
async fn post_success(api_base: &str, token: &str, repo: &str, sha: &str) -> anyhow::Result<()> {
  charliebot_core::tls::ensure_crypto_provider();
  let http =
    Client::builder().timeout(REQUEST_TIMEOUT).build().context("cannot build the HTTP client")?;
  let payload = json!({
    "state": "success",
    "context": SCREENSHOTS_CONTEXT,
    "description": "the screenshot check of the landing passed",
  });
  let response = http
    .post(format!("{api_base}repos/{repo}/statuses/{sha}"))
    .bearer_auth(token)
    .header(header::ACCEPT, github_rest::ACCEPT_JSON)
    .header(header::CONTENT_TYPE, APPLICATION_JSON)
    .header(github_rest::API_VERSION_HEADER, github_rest::API_VERSION)
    .header(header::USER_AGENT, "charliebot")
    .body(serde_json::to_vec(&payload)?)
    .send()
    .await
    .with_context(|| format!("POST repos/{repo}/statuses/{sha} failed"))?;
  let status = response.status();
  if !status.is_success() {
    let body = response.text().await.unwrap_or_default();
    bail!("GitHub refused the {SCREENSHOTS_CONTEXT} status on {sha} with {status}: {body}");
  }
  Ok(())
}

/// A one-shot HTTP server that answers the first request with `answer` and returns the request text it read.
#[cfg(test)]
pub(super) fn serve_once(answer: &'static str) -> (String, std::thread::JoinHandle<String>) {
  use std::io::{Read, Write};
  let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port is free");
  let base = format!("http://{}/", listener.local_addr().expect("the listener has an address"));
  let handle = std::thread::spawn(move || {
    let (mut stream, _) = listener.accept().expect("the request arrives");
    let mut request = vec![0u8; 8192];
    let read = stream.read(&mut request).expect("the request reads");
    stream.write_all(answer.as_bytes()).expect("the answer writes");
    String::from_utf8_lossy(&request[..read]).into_owned()
  });
  (base, handle)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn the_status_posts_success_to_the_head_commit_with_the_token() {
    let (base, handle) =
      serve_once("HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let sha = "a".repeat(40);

    post_success(&base, "synthetic-token", "owner/repo", &sha)
      .await
      .expect("the status is written");

    let request = handle.join().expect("the server finishes");
    assert!(request.starts_with(&format!("POST /repos/owner/repo/statuses/{sha} ")), "{request}");
    assert!(
      request.contains("authorization: Bearer synthetic-token")
        || request.contains("Authorization: Bearer synthetic-token")
    );
    assert!(
      request.contains("\"state\":\"success\"") && request.contains(SCREENSHOTS_CONTEXT),
      "{request}"
    );
  }

  #[tokio::test]
  async fn a_refused_status_fails_and_names_the_status() {
    let (base, handle) = serve_once(
      "HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno",
    );
    let sha = "b".repeat(40);

    let refusal = post_success(&base, "synthetic-token", "owner/repo", &sha)
      .await
      .expect_err("the status is refused");

    handle.join().expect("the server finishes");
    assert!(refusal.to_string().contains("422"), "{refusal:#}");
  }
}
