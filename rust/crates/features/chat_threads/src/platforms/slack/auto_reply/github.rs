//! The GitHub reads of the auto-reply: code and issue search, repository visibility, and the issues and pull requests a
//! message links. Each call is a GET with the operator's token. A repository that GitHub does not show answers 404.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use charliebot_compat::http_client::{self, Settings};
use chrono::NaiveDate;
use http::StatusCode;
use regex::Regex;
use reqwest::{Client, Url};
use serde_json::Value;

use super::decision::SourceKind;
use super::sources::link_of;
use super::ts::SlackTs;

pub const GITHUB_API_BASE: &str = "https://api.github.com/";
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const USER_AGENT: &str = "charliebot";
const ACCEPT_JSON: &str = "application/vnd.github+json";
const ACCEPT_TEXT_MATCH: &str = "application/vnd.github.text-match+json";
const SEARCH_PAGE_SIZE: u64 = 10;

/// One GitHub result: its repository, its text, its link and, for an issue or pull request, its last update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
  pub kind: SourceKind,
  pub full_name: String,
  pub text: String,
  pub link: Option<String>,
  pub updated: Option<SlackTs>,
}

impl Hit {
  pub fn owner(&self) -> &str {
    self.full_name.split_once('/').map_or("", |(owner, _)| owner)
  }
}

/// One page of search results. `more` says whether a later page holds further results.
pub struct SearchPage {
  pub hits: Vec<Hit>,
  pub more: bool,
}

pub struct GithubReader {
  http: Client,
  api_base: String,
  token: String,
}

impl GithubReader {
  pub fn new(api_base: String, token: String) -> Result<Self> {
    let http =
      http_client::client(&Settings::from_env()).context("build the GitHub read client")?;
    Ok(Self { http, api_base, token })
  }

  /// Page `page` of code results of `org` for `words`, with the matched fragments as the text. Code search has no
  /// date filter, so its results carry no time.
  pub async fn search_code(&self, words: &str, org: &str, page: u64) -> Result<SearchPage> {
    let query = [
      ("q", format!("{words} org:{org}")),
      ("per_page", SEARCH_PAGE_SIZE.to_string()),
      ("page", page.to_string()),
    ];
    let payload = self
      .get("search/code", &query, ACCEPT_TEXT_MATCH)
      .await?
      .context("search/code is not found")?;
    let hits = items(&payload)?.iter().map(code_hit).collect::<Result<Vec<_>>>()?;
    search_page(&payload, page, hits)
  }

  /// Page `page` of issue and pull request results of `org` for `words`, last updated on or before `as_of_day` (UTC).
  pub async fn search_issues(
    &self,
    words: &str,
    org: &str,
    as_of_day: NaiveDate,
    page: u64,
  ) -> Result<SearchPage> {
    let query = [
      ("q", format!("{words} org:{org} updated:<={as_of_day}")),
      ("per_page", SEARCH_PAGE_SIZE.to_string()),
      ("page", page.to_string()),
    ];
    let payload = self
      .get("search/issues", &query, ACCEPT_JSON)
      .await?
      .context("search/issues is not found")?;
    let hits = items(&payload)?.iter().map(issue_hit).collect::<Result<Vec<_>>>()?;
    search_page(&payload, page, hits)
  }

  /// The issue or pull request `number` of `owner`'s `repo`, or None when GitHub does not show it.
  pub async fn linked(&self, owner: &str, repo: &str, number: u64) -> Result<Option<Hit>> {
    let path = format!("repos/{owner}/{repo}/issues/{number}");
    match self.get(&path, &[], ACCEPT_JSON).await? {
      Some(item) => Ok(Some(issue_hit(&item)?)),
      None => Ok(None),
    }
  }

  /// The visibility of the repository `full_name`, or None when GitHub does not show it or names no visibility.
  pub async fn visibility(&self, full_name: &str) -> Result<Option<String>> {
    let repo = self.get(&format!("repos/{full_name}"), &[], ACCEPT_JSON).await?;
    Ok(repo.and_then(|repo| repo.get("visibility").and_then(Value::as_str).map(str::to_string)))
  }

  /// Whether the default branch of `full_name` has a commit after `as_of`.
  pub async fn changed_since(&self, full_name: &str, as_of: SlackTs) -> Result<bool> {
    let query = [("since", as_of.rfc3339()?), ("per_page", "1".to_string())];
    let commits = self
      .get(&format!("repos/{full_name}/commits"), &query, ACCEPT_JSON)
      .await?
      .with_context(|| format!("GitHub commits of {full_name} are not found"))?;
    let list = commits
      .as_array()
      .with_context(|| format!("GitHub commits of {full_name} are not a list"))?;
    Ok(!list.is_empty())
  }

  /// A GET of `path`. A 404 answers None; any other failure is an error.
  async fn get(&self, path: &str, query: &[(&str, String)], accept: &str) -> Result<Option<Value>> {
    let url = Url::parse_with_params(
      &format!("{}{path}", self.api_base),
      query.iter().map(|(name, value)| (*name, value.as_str())),
    )?;
    let response = self
      .http
      .get(url)
      .bearer_auth(&self.token)
      .header(http::header::ACCEPT, accept)
      .header(http::header::USER_AGENT, USER_AGENT)
      .timeout(READ_TIMEOUT)
      .send()
      .await?;
    if response.status() == StatusCode::NOT_FOUND {
      return Ok(None);
    }
    let bytes = response.error_for_status()?.bytes().await?;
    let payload =
      serde_json::from_slice(&bytes).with_context(|| format!("GitHub {path} is not JSON"))?;
    Ok(Some(payload))
  }
}

/// The repository facts one decision reads, each read once: a repository's visibility, and whether its default branch
/// changed after the decision's as-of time.
#[derive(Default)]
pub struct RepoFacts {
  visibility: HashMap<String, Option<String>>,
  changed: HashMap<String, bool>,
}

impl RepoFacts {
  pub async fn visibility(
    &mut self,
    github: &GithubReader,
    full_name: &str,
  ) -> Result<Option<String>> {
    if let Some(known) = self.visibility.get(full_name) {
      return Ok(known.clone());
    }
    let fetched = github.visibility(full_name).await?;
    self.visibility.insert(full_name.to_string(), fetched.clone());
    Ok(fetched)
  }

  pub async fn changed_since(
    &mut self,
    github: &GithubReader,
    full_name: &str,
    as_of: SlackTs,
  ) -> Result<bool> {
    if let Some(known) = self.changed.get(full_name) {
      return Ok(*known);
    }
    let changed = github.changed_since(full_name, as_of).await?;
    self.changed.insert(full_name.to_string(), changed);
    Ok(changed)
  }
}

/// The issues and pull requests a message links, as (owner, repository, number).
pub fn linked_issues(text: &str) -> Vec<(String, String, u64)> {
  static LINK: OnceLock<Regex> = OnceLock::new();
  let pattern = LINK.get_or_init(|| {
    Regex::new(r"https://github\.com/([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/(?:pull|issues)/([0-9]+)")
      .expect("the link pattern is valid")
  });
  pattern
    .captures_iter(text)
    .filter_map(|captures| {
      Some((captures[1].to_string(), captures[2].to_string(), captures[3].parse().ok()?))
    })
    .collect()
}

fn search_page(payload: &Value, page: u64, hits: Vec<Hit>) -> Result<SearchPage> {
  let total = payload
    .get("total_count")
    .and_then(Value::as_u64)
    .context("GitHub search response has no total_count")?;
  Ok(SearchPage { hits, more: page * SEARCH_PAGE_SIZE < total })
}

fn items(payload: &Value) -> Result<&Vec<Value>> {
  payload.get("items").and_then(Value::as_array).context("GitHub search response has no items list")
}

/// A code result. Its matched fragments are its text, so a result without them is an error, never an empty text: the
/// request asks for `text_matches`, and a result that lacks it or holds an unreadable fragment cannot be checked.
fn code_hit(item: &Value) -> Result<Hit> {
  let path = text_field(item, "path")?;
  let matches = item
    .get("text_matches")
    .and_then(Value::as_array)
    .with_context(|| format!("GitHub code result {path} has no text_matches list"))?;
  if matches.is_empty() {
    anyhow::bail!("GitHub code result {path} has an empty text_matches list");
  }
  let fragments =
    matches.iter().map(|m| text_field(m, "fragment")).collect::<Result<Vec<String>>>()?;
  Ok(Hit {
    kind: SourceKind::GithubCode,
    full_name: repository_name(item)?,
    text: format!("{path}\n{}", fragments.join("\n")),
    link: link_of(item.get("html_url").and_then(Value::as_str)),
    updated: None,
  })
}

/// An issue or pull request. Its last update is required: a result without one cannot be checked against the as-of
/// time.
fn issue_hit(item: &Value) -> Result<Hit> {
  let kind = if item.get("pull_request").is_some() {
    SourceKind::GithubPull
  } else {
    SourceKind::GithubIssue
  };
  let stamp = text_field(item, "updated_at")?;
  let updated = SlackTs::from_secs(
    chrono::DateTime::parse_from_rfc3339(&stamp)
      .with_context(|| format!("GitHub updated_at {stamp} is not RFC 3339"))?
      .timestamp(),
  );
  // An issue with no description carries `body: null`, which is its real text: no description.
  let body = item.get("body").and_then(Value::as_str).unwrap_or_default();
  Ok(Hit {
    kind,
    full_name: repository_name(item)?,
    text: format!("{}\n{body}", text_field(item, "title")?),
    link: link_of(item.get("html_url").and_then(Value::as_str)),
    updated: Some(updated),
  })
}

/// The `owner/repo` name of a result: a code result names it, an issue names it in its `repository_url`.
fn repository_name(item: &Value) -> Result<String> {
  if let Some(name) = item.pointer("/repository/full_name").and_then(Value::as_str) {
    return Ok(name.to_string());
  }
  let url = text_field(item, "repository_url")?;
  let mut parts = url.rsplit('/');
  let repo = parts.next().context("GitHub repository_url has no repository")?;
  let owner = parts.next().context("GitHub repository_url has no owner")?;
  Ok(format!("{owner}/{repo}"))
}

fn text_field(item: &Value, field: &str) -> Result<String> {
  item
    .get(field)
    .and_then(Value::as_str)
    .map(str::to_string)
    .with_context(|| format!("GitHub result has no string {field}"))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::{issue_hit, linked_issues};
  use crate::platforms::slack::auto_reply::decision::SourceKind;

  #[test]
  fn linked_pull_requests_and_issues_are_found_in_message_text() {
    let found = linked_issues(
      "see https://github.com/example-org/tools/pull/12 and https://github.com/example-org/tools/issues/3, not https://example.test/x",
    );
    assert_eq!(
      found,
      vec![
        ("example-org".to_string(), "tools".to_string(), 12),
        ("example-org".to_string(), "tools".to_string(), 3),
      ]
    );
  }

  #[test]
  fn an_issue_needs_its_update_time_and_an_empty_link_is_no_link() {
    let item = json!({
      "title": "Rollout", "body": null, "html_url": "", "updated_at": "2025-12-16T00:00:00Z",
      "repository_url": "https://api.github.test/repos/example-org/tools", "pull_request": {}
    });
    let hit = issue_hit(&item).unwrap();
    assert_eq!(hit.kind, SourceKind::GithubPull);
    assert_eq!(hit.link, None);
    assert_eq!(hit.text, "Rollout\n");
    let mut without_update = item.clone();
    without_update.as_object_mut().unwrap().remove("updated_at");
    assert!(issue_hit(&without_update).is_err());
  }
}
