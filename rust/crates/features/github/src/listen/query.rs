//! The GraphQL reads of the poll: one query for a batch of pull requests, and the follow-up queries for a connection
//! that holds more than one page of 100 items.

use std::collections::HashMap;
use std::future::Future;

use anyhow::{Context, bail};
use charliebot_tasks::github_api::{GhOutput, GraphOutcome, graphql};
use serde_json::{Value, json};

use super::PullRequestRef;

/// The pull requests one query reads. Each takes about 10,400 of GitHub's 500,000 nodes for a query.
pub const BATCH: usize = 20;

const AUTHOR: &str = "author { login __typename }";
const ACTOR: &str = "actor { login __typename }";
const PAGE: &str = "pageInfo { hasNextPage endCursor }";

fn review_comment_fields() -> String {
  format!("{PAGE} nodes {{ id body path line originalLine url createdAt {AUTHOR} }}")
}

fn review_fields() -> String {
  let comments = review_comment_fields();
  format!(
    "{PAGE} nodes {{ id state body url submittedAt {AUTHOR} comments(first: 100) {{ {comments} }} }}"
  )
}

fn comment_fields() -> String {
  format!("{PAGE} nodes {{ id body url createdAt {AUTHOR} }}")
}

fn context_fields() -> String {
  format!(
    "{PAGE} nodes {{ __typename ... on CheckRun {{ id name conclusion completedAt detailsUrl }} \
     ... on StatusContext {{ id context state createdAt targetUrl }} }}"
  )
}

fn timeline_fields() -> String {
  format!(
    "{PAGE} nodes {{ __typename ... on MergedEvent {{ id createdAt {ACTOR} }} \
     ... on ClosedEvent {{ id createdAt {ACTOR} }} }}"
  )
}

const TIMELINE_TYPES: &str = "itemTypes: [MERGED_EVENT, CLOSED_EVENT]";

fn batch_query(pulls: &[PullRequestRef]) -> String {
  let fragment = format!(
    "fragment P on PullRequest {{ id number title url state mergedAt closedAt mergeable headRefOid baseRefOid \
     baseRefName reviews(first: 100) {{ {} }} comments(first: 100) {{ {} }} \
     commits(last: 1) {{ nodes {{ commit {{ id statusCheckRollup {{ contexts(first: 100) {{ {} }} }} }} }} }} \
     timelineItems(first: 100, {TIMELINE_TYPES}) {{ {} }} }}",
    review_fields(),
    comment_fields(),
    context_fields(),
    timeline_fields(),
  );
  let repositories: Vec<String> = pulls
    .iter()
    .enumerate()
    .map(|(index, pull)| {
      format!(
        "p{index}: repository(owner: {}, name: {}) {{ pullRequest(number: {}) {{ ...P }} }}",
        json!(pull.owner),
        json!(pull.repo),
        pull.number
      )
    })
    .collect();
  format!("query {{ viewer {{ login }} {} }} {fragment}", repositories.join(" "))
}

/// What one pull request of a batch came back as.
pub enum Read {
  /// The pull request, with every page of its connections.
  Found(Box<Value>),
  /// GitHub answered that it does not exist.
  NotFound,
  /// An error on this pull request alone; the next poll reads it again.
  Failed(String),
}

/// What one batch came back as.
pub enum Batch {
  /// The login that ran the query, and one read for each pull request, in order.
  Reads {
    viewer: String,
    reads: Vec<Read>,
  },
  RateLimited {
    reset: i64,
  },
}

/// Reads `pulls`, at most `BATCH` of them.
pub async fn read<Run, Fut>(run: &Run, pulls: &[PullRequestRef]) -> anyhow::Result<Batch>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let (mut data, errors) = match graphql(run, &batch_query(pulls)).await? {
    GraphOutcome::Body { data, errors } => (data, errors),
    GraphOutcome::RateLimited { reset } => return Ok(Batch::RateLimited { reset }),
  };
  let mut failed: HashMap<String, (bool, String)> = HashMap::new();
  for error in &errors {
    let Some(alias) = error["path"][0].as_str() else {
      bail!("the pull-request query failed: {error}");
    };
    let not_found = error["type"] == "NOT_FOUND";
    let entry = failed.entry(alias.to_string()).or_insert((not_found, error.to_string()));
    entry.0 &= not_found;
  }
  let viewer =
    data["viewer"]["login"].as_str().context("the query answered no viewer login")?.to_string();
  let mut reads = Vec::with_capacity(pulls.len());
  for index in 0..pulls.len() {
    let alias = format!("p{index}");
    reads.push(match failed.get(&alias) {
      Some((true, _)) => Read::NotFound,
      Some((false, error)) => Read::Failed(error.clone()),
      None => {
        let mut pull = data[&alias]["pullRequest"].take();
        if pull.is_object() {
          match complete(run, &mut pull).await {
            Ok(()) => Read::Found(Box::new(pull)),
            Err(error) => Read::Failed(format!("{error:#}")),
          }
        } else {
          Read::Failed("the query answered no pull request and no error".to_string())
        }
      }
    });
  }
  Ok(Batch::Reads { viewer, reads })
}

/// Reads the later pages of every connection of `pull` that holds more than one.
async fn complete<Run, Fut>(run: &Run, pull: &mut Value) -> anyhow::Result<()>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let id = pull["id"].as_str().context("a pull request has no id")?.to_string();
  let on_pull = |connection: &str, arguments: &str, fields: String| {
    (id.clone(), "PullRequest", connection.to_string(), arguments.to_string(), fields)
  };
  for (node, kind, connection, arguments, fields) in [
    on_pull("reviews", "", review_fields()),
    on_pull("comments", "", comment_fields()),
    on_pull("timelineItems", TIMELINE_TYPES, timeline_fields()),
  ] {
    let target = &mut pull[&connection];
    extend(run, target, &node, kind, &connection, &arguments, &fields).await?;
  }
  let reviews = pull["reviews"]["nodes"].as_array_mut().context("reviews has no nodes")?;
  for review in reviews {
    let id = review["id"].as_str().context("a review has no id")?.to_string();
    let target = &mut review["comments"];
    extend(run, target, &id, "PullRequestReview", "comments", "", &review_comment_fields()).await?;
  }
  let commit = &mut pull["commits"]["nodes"][0]["commit"];
  if commit["statusCheckRollup"].is_object() {
    let id = commit["id"].as_str().context("the head commit has no id")?.to_string();
    extend_contexts(run, &mut commit["statusCheckRollup"]["contexts"], &id).await?;
  }
  Ok(())
}

/// The later pages of `target`, the connection `connection` of the node `node`, appended to its nodes.
async fn extend<Run, Fut>(
  run: &Run,
  target: &mut Value,
  node: &str,
  kind: &str,
  connection: &str,
  arguments: &str,
  fields: &str,
) -> anyhow::Result<()>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  pages(run, target, |cursor| {
    format!(
      "query {{ node(id: {}) {{ ... on {kind} {{ {connection}(first: 100, after: {cursor}, {arguments}) \
       {{ {fields} }} }} }} }}",
      json!(node)
    )
  }, &["node", connection])
  .await
}

/// The later pages of the head commit's checks.
async fn extend_contexts<Run, Fut>(
  run: &Run,
  target: &mut Value,
  commit: &str,
) -> anyhow::Result<()>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let fields = context_fields();
  pages(run, target, |cursor| {
    format!(
      "query {{ node(id: {}) {{ ... on Commit {{ statusCheckRollup {{ contexts(first: 100, after: {cursor}) \
       {{ {fields} }} }} }} }} }}",
      json!(commit)
    )
  }, &["node", "statusCheckRollup", "contexts"])
  .await
}

async fn pages<Run, Fut>(
  run: &Run,
  target: &mut Value,
  query: impl Fn(Value) -> String,
  path: &[&str],
) -> anyhow::Result<()>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  while target["pageInfo"]["hasNextPage"] == true {
    let cursor = target["pageInfo"]["endCursor"].clone();
    let GraphOutcome::Body { data, errors } = graphql(run, &query(cursor)).await? else {
      bail!("a rate limit stopped a later page");
    };
    if !errors.is_empty() {
      bail!("a later page failed: {}", Value::Array(errors));
    }
    let mut page = path.iter().fold(data, |mut value, key| value[*key].take());
    let added = page["nodes"].as_array_mut().context("a later page has no nodes")?;
    let added = std::mem::take(added);
    target["nodes"].as_array_mut().context("a connection has no nodes")?.extend(added);
    target["pageInfo"] = page["pageInfo"].take();
  }
  Ok(())
}
