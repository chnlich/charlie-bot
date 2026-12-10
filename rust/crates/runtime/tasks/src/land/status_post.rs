//! The `charliebot/screenshots` commit status that a landing writes on the head commit once its screenshot check passes.
//!
//! The write is one REST call with the App token that `github.app_token_command` mints for the repository. It does not
//! run through `gh`: the agent's gh wrapper refuses every agent write of a commit status, and the landing is not an agent
//! call.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use reqwest::header;
use serde_json::json;
use tokio::process::Command;

/// The GitHub REST API base that the status write posts to.
pub(super) const API_BASE: &str = "https://api.github.com/";
/// The commit status context that the screenshot check writes.
pub const SCREENSHOTS_CONTEXT: &str = "charliebot/screenshots";

const TOKEN_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes a success status for `sha` in `repo` (`owner/name`), with the App token that `token_command` mints for it.
pub(super) async fn write_success(token_command: &str, repo: &str, sha: &str) -> anyhow::Result<()> {
  write_success_at(API_BASE, token_command, repo, sha).await
}

/// The status write against `api_base`, with the token that `token_command` mints for `repo`. `write_success` names the
/// GitHub API; a test names a stand-in server.
pub(super) async fn write_success_at(api_base: &str, token_command: &str, repo: &str, sha: &str) -> anyhow::Result<()> {
  let token = mint_token(token_command, repo).await?;
  post_success(api_base, &token, repo, sha).await
}

/// The line that a landing on a GitHub origin prints when the host sets no App token command. The landing then writes
/// no status, so GitHub has none for `sha`, and the line names the setting that governs the write.
pub fn unset_line(sha: &str) -> String {
  format!(
    "the {SCREENSHOTS_CONTEXT} status on {sha} was not written: github.app_token_command is unset on this host, so \
     GitHub has no status for the commit"
  )
}

/// The token that `command --write <repo>` prints. The command's stderr is not shown: it may name a credential.
async fn mint_token(command: &str, repo: &str) -> anyhow::Result<String> {
  let output = tokio::time::timeout(
    TOKEN_TIMEOUT,
    Command::new(command).args(["--write", repo]).stdin(Stdio::null()).stderr(Stdio::null()).output(),
  )
  .await
  .with_context(|| format!("the App token command {command} timed out after {}s", TOKEN_TIMEOUT.as_secs()))?
  .with_context(|| format!("the App token command {command} failed to start"))?;
  anyhow::ensure!(output.status.success(), "the App token command {command} --write {repo} exited {}", output.status);
  let token = String::from_utf8(output.stdout).context("the App token command printed no UTF-8 token")?;
  let token = token.trim().to_string();
  anyhow::ensure!(!token.is_empty(), "the App token command {command} --write {repo} printed no token");
  Ok(token)
}

/// The POST of the success status. A per-call client, since a landing writes one status.
async fn post_success(api_base: &str, token: &str, repo: &str, sha: &str) -> anyhow::Result<()> {
  charliebot_core::tls::ensure_crypto_provider();
  let http = reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().context("cannot build the HTTP client")?;
  let payload = json!({
    "state": "success",
    "context": SCREENSHOTS_CONTEXT,
    "description": "the screenshot check of the landing passed",
  });
  let response = http
    .post(format!("{api_base}repos/{repo}/statuses/{sha}"))
    .bearer_auth(token)
    .header(header::ACCEPT, "application/vnd.github+json")
    .header(header::CONTENT_TYPE, APPLICATION_JSON)
    .header("X-GitHub-Api-Version", "2022-11-28")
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
    let (base, handle) = serve_once("HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let sha = "a".repeat(40);

    post_success(&base, "synthetic-token", "owner/repo", &sha).await.expect("the status is written");

    let request = handle.join().expect("the server finishes");
    assert!(request.starts_with(&format!("POST /repos/owner/repo/statuses/{sha} ")), "{request}");
    assert!(
      request.contains("authorization: Bearer synthetic-token")
        || request.contains("Authorization: Bearer synthetic-token")
    );
    assert!(request.contains("\"state\":\"success\"") && request.contains(SCREENSHOTS_CONTEXT), "{request}");
  }

  #[tokio::test]
  async fn a_refused_status_fails_and_names_the_status() {
    let (base, handle) =
      serve_once("HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno");
    let sha = "b".repeat(40);

    let refusal = post_success(&base, "synthetic-token", "owner/repo", &sha).await.expect_err("the status is refused");

    handle.join().expect("the server finishes");
    assert!(refusal.to_string().contains("422"), "{refusal:#}");
  }
}
