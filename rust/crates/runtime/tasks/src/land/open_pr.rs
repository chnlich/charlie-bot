use anyhow::Context;
use charliebot_core::github_rest;
use serde_json::Value;

/// One open PR of the task branch.
pub(super) struct OpenPr {
  pub(super) number: i64,
  pub(super) head_sha: String,
  pub(super) url: String,
  pub(super) title: String,
  pub(super) body: String,
}

/// A pull request object of GitHub's REST API.
pub(super) fn parse_open_pr(pr: &Value) -> anyhow::Result<OpenPr> {
  let number =
    pr.get("number").and_then(Value::as_i64).context("GitHub answered a PR without a number")?;
  let field = |name: &str, value: Option<&Value>| {
    value
      .and_then(Value::as_str)
      .map(str::to_string)
      .with_context(|| format!("GitHub answered PR #{number} without {name}"))
  };
  let body = match pr.get("body") {
    Some(Value::String(body)) => body.clone(),
    Some(Value::Null) => String::new(),
    _ => anyhow::bail!("GitHub answered PR #{number} without a body"),
  };
  Ok(OpenPr {
    number,
    head_sha: field("a head sha", pr.pointer(github_rest::PULL_HEAD_SHA_POINTER))?,
    url: field("a url", pr.get("html_url"))?,
    title: field("a title", pr.get("title"))?,
    body,
  })
}
