//! The GitHub reads of the auto-reply: the repositories of an org, code and issue search, a file as
//! it stood at a time, and the issues and pull requests a message links. Each call is a GET with
//! the operator's token. A repository that GitHub does not show answers 404.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::github_rest::{self, WEB_BASE};
use chrono::{DateTime, NaiveDate};
use http::StatusCode;
use regex::Regex;
use reqwest::{Client, Url};
use serde_json::Value;

use super::decision::SourceKind;
use super::rate_limit;
use super::sources::link_of;
use super::ts::SlackTs;

/// The GitHub REST API base that the auto-reply reads: the value of `charliebot_core::github_rest::API_BASE`.
pub const GITHUB_API_BASE: &str = github_rest::API_BASE;
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const USER_AGENT: &str = "charliebot";
/// GitHub's largest page. A search reads one: org-wide results share it with the private
/// repositories.
const PAGE_SIZE: usize = 100;
/// The pages of a repository's pull requests that one replacement check reads, newest first.
const PULL_PAGES: usize = 5;
/// The file that says what a repository is.
pub const README: &str = "README.md";

/// One repository of an org, as `owner/repo`.
#[derive(Clone, Debug)]
pub struct Repository {
  pub full_name: String,
  pub description: String,
  pub visibility: Option<String>,
}

/// Where a pull request stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullStatus {
  Open,
  Merged,
  ClosedUnmerged,
}

/// One file of a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoFile {
  /// The repository, as `owner/repo`.
  pub full_name: String,
  pub path: String,
}

/// The owner of the repository `full_name`.
pub fn owner(full_name: &str) -> &str {
  full_name.split_once('/').map_or("", |(owner, _)| owner)
}

/// One issue or pull request: its repository, its text, its link and its last update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
  pub kind: SourceKind,
  pub full_name: String,
  pub text: String,
  pub link: Option<String>,
  pub updated: SlackTs,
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

  /// Every repository of `org` that the token shows, archived ones too, the last changed first.
  pub async fn repositories(&self, org: &str) -> Result<Vec<Repository>> {
    let mut repositories = Vec::new();
    for page in 1.. {
      let query = [
        ("sort", "pushed".to_string()),
        ("per_page", PAGE_SIZE.to_string()),
        ("page", page.to_string()),
      ];
      let path = format!("orgs/{org}/repos");
      let payload =
        self.get(&path, &query).await?.with_context(|| format!("{path} is not found"))?;
      let list = payload.as_array().with_context(|| format!("{path} is not a list"))?;
      for item in list {
        let text = |field: &str| item.get(field).and_then(Value::as_str).map(str::to_string);
        repositories.push(Repository {
          full_name: text_field(item, "full_name")?,
          description: text("description").unwrap_or_default(),
          visibility: text("visibility"),
        });
      }
      if list.len() < PAGE_SIZE {
        break;
      }
    }
    Ok(repositories)
  }

  /// The files of `scope` (its `org:` and `repo:` qualifiers) that hold `words`. Code search reads
  /// the newest commit and carries no time.
  pub async fn search_code(&self, words: &str, scope: &str) -> Result<Vec<RepoFile>> {
    let payload = self.search("search/code", format!("{words} {scope}")).await?;
    items(&payload)?
      .iter()
      .map(|item| {
        Ok(RepoFile { full_name: repository_name(item)?, path: text_field(item, "path")? })
      })
      .collect()
  }

  /// The issues and pull requests of `scope` that hold `words`, last updated on or before
  /// `as_of_day` (UTC).
  pub async fn search_issues(
    &self,
    words: &str,
    scope: &str,
    as_of_day: NaiveDate,
  ) -> Result<Vec<Hit>> {
    let query = format!("{words} {scope} updated:<={as_of_day}");
    let payload = self.search("search/issues", query).await?;
    items(&payload)?.iter().map(issue_hit).collect()
  }

  async fn search(&self, path: &str, query: String) -> Result<Value> {
    let query = [("q", query), ("per_page", PAGE_SIZE.to_string())];
    self.get(path, &query).await?.with_context(|| format!("{path} is not found"))
  }

  /// The issue or pull request `number` of `owner`'s `repo`, or None when GitHub does not show it.
  pub async fn linked(&self, owner: &str, repo: &str, number: u64) -> Result<Option<Hit>> {
    let path = format!("repos/{owner}/{repo}/issues/{number}");
    match self.get(&path, &[]).await? {
      Some(item) => Ok(Some(issue_hit(&item)?)),
      None => Ok(None),
    }
  }

  /// The newest commit of the default branch of `full_name` at `as_of`, or None when it had none
  /// yet.
  pub async fn commit_at(&self, full_name: &str, as_of: SlackTs) -> Result<Option<String>> {
    let query = [("until", as_of.rfc3339()?), ("per_page", "1".to_string())];
    let commits = match self.get(&format!("repos/{full_name}/commits"), &query).await {
      // GitHub answers 409 for a repository that holds no commit at all.
      Err(error)
        if error.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::status)
          == Some(StatusCode::CONFLICT) =>
      {
        return Ok(None);
      }
      commits => {
        commits?.with_context(|| format!("GitHub commits of {full_name} are not found"))?
      }
    };
    let list = commits
      .as_array()
      .with_context(|| format!("GitHub commits of {full_name} are not a list"))?;
    list.first().map(|commit| text_field(commit, "sha")).transpose()
  }

  /// The text of `file` at `commit`, or None when the commit does not hold it.
  pub async fn file_at(&self, file: &RepoFile, commit: &str) -> Result<Option<String>> {
    let path = format!("repos/{}/contents/{}", file.full_name, file.path);
    let bytes = self.read(&path, &[("ref", commit.to_string())], github_rest::ACCEPT_RAW).await?;
    Ok(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
  }

  /// A GET of `path` as JSON. A 404 answers None; any other failure is an error.
  async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Option<Value>> {
    let Some(bytes) = self.read(path, query, github_rest::ACCEPT_JSON).await? else {
      return Ok(None);
    };
    let payload =
      serde_json::from_slice(&bytes).with_context(|| format!("GitHub {path} is not JSON"))?;
    Ok(Some(payload))
  }

  /// A GET of `path`. A 404 answers None; a rate-limit refusal is waited out and sent again; any
  /// other failure is an error.
  async fn read(
    &self,
    path: &str,
    query: &[(&str, String)],
    accept: &str,
  ) -> Result<Option<Vec<u8>>> {
    let mut url = Url::parse(&self.api_base)?;
    url
      .path_segments_mut()
      .map_err(|()| anyhow::anyhow!("the GitHub API base holds no path"))?
      .pop_if_empty()
      .extend(path.split('/'));
    url.query_pairs_mut().extend_pairs(query.iter().map(|(name, value)| (*name, value.as_str())));
    let mut waited = Duration::ZERO;
    loop {
      let response = self
        .http
        .get(url.clone())
        .bearer_auth(&self.token)
        .header(http::header::ACCEPT, accept)
        .header(http::header::USER_AGENT, USER_AGENT)
        .timeout(READ_TIMEOUT)
        .send()
        .await?;
      if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
      }
      if let Some(asked) = rate_limit::wait_asked(response.status(), response.headers()) {
        waited = rate_limit::wait(path, asked, waited).await?;
        continue;
      }
      return Ok(Some(response.error_for_status()?.bytes().await?.to_vec()));
    }
  }

  /// Where pull request `number` of `full_name` stands, or None when GitHub shows no pull request
  /// by that number.
  pub async fn pull_status(&self, full_name: &str, number: u64) -> Result<Option<PullStatus>> {
    let Some(pull) = self.get(&format!("repos/{full_name}/pulls/{number}"), &[]).await? else {
      return Ok(None);
    };
    if pull.get("merged_at").and_then(Value::as_str).is_some() {
      return Ok(Some(PullStatus::Merged));
    }
    match text_field(&pull, "state")?.as_str() {
      "open" => Ok(Some(PullStatus::Open)),
      "closed" => Ok(Some(PullStatus::ClosedUnmerged)),
      other => bail!("GitHub pull request {full_name}#{number} has the state {other}"),
    }
  }

  /// The pull requests of `full_name` opened after pull request `number`, newest first, as (number,
  /// body). The scan reads at most PULL_PAGES pages, so a later pull request past them is not seen.
  pub async fn pulls_after(&self, full_name: &str, number: u64) -> Result<Vec<(u64, String)>> {
    let path = format!("repos/{full_name}/pulls");
    let mut later = Vec::new();
    for page in 1..=PULL_PAGES {
      let query = [
        ("state", "all".to_string()),
        ("sort", "created".to_string()),
        ("direction", "desc".to_string()),
        ("per_page", PAGE_SIZE.to_string()),
        ("page", page.to_string()),
      ];
      let payload =
        self.get(&path, &query).await?.with_context(|| format!("{path} is not found"))?;
      let list = payload.as_array().with_context(|| format!("{path} is not a list"))?;
      for item in list {
        let pull_number = item
          .get("number")
          .and_then(Value::as_u64)
          .with_context(|| format!("a pull request of {full_name} has no number"))?;
        if pull_number <= number {
          return Ok(later);
        }
        let body = item.get("body").and_then(Value::as_str).unwrap_or_default();
        later.push((pull_number, body.to_string()));
      }
      if list.len() < PAGE_SIZE {
        break;
      }
    }
    Ok(later)
  }

  /// The visibility GitHub shows for `full_name` to the token, or None when the token cannot see
  /// the repository.
  pub async fn visibility(&self, full_name: &str) -> Result<Option<String>> {
    let Some(repo) = self.get(&format!("repos/{full_name}"), &[]).await? else {
      return Ok(None);
    };
    Ok(repo.get("visibility").and_then(Value::as_str).map(str::to_string))
  }
}

/// The issues and pull requests a message links, as (owner, repository, number).
pub fn linked_issues(text: &str) -> Vec<(String, String, u64)> {
  static LINK: OnceLock<Regex> = OnceLock::new();
  let pattern = LINK.get_or_init(|| {
    Regex::new(&format!(
      r"{}([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/(?:pull|issues)/([0-9]+)",
      regex::escape(WEB_BASE)
    ))
    .expect("the link pattern is valid")
  });
  pattern
    .captures_iter(text)
    .filter_map(|captures| {
      Some((captures[1].to_string(), captures[2].to_string(), captures[3].parse().ok()?))
    })
    .collect()
}

fn items(payload: &Value) -> Result<&Vec<Value>> {
  payload.get("items").and_then(Value::as_array).context("GitHub search response has no items list")
}

/// An issue or pull request. Its last update is required: a result without one cannot be checked
/// against the as-of time.
fn issue_hit(item: &Value) -> Result<Hit> {
  let kind = if item.get("pull_request").is_some() {
    SourceKind::GithubPull
  } else {
    SourceKind::GithubIssue
  };
  let stamp = text_field(item, "updated_at")?;
  let updated = SlackTs::from_secs(
    DateTime::parse_from_rfc3339(&stamp)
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
    updated,
  })
}

/// The `owner/repo` name of a result: a code result names it, an issue names it in its
/// `repository_url`.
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
