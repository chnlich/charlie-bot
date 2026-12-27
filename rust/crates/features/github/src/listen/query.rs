//! The GraphQL reads of the poll: one query for a batch of pull requests, one for the inline comments of the reviews
//! the batch holds, and the follow-up queries for a connection that holds more than one page of 100 items.
//!
//! GitHub prices a query by the requests its connections could need. Comments nested under the reviews of a pull request
//! count one request for each of the 100 possible reviews, so the second query asks for the existing reviews alone.

use std::collections::HashMap;
use std::future::Future;

use anyhow::{Context, bail};
use charliebot_tasks::github_api::{GhOutput, GraphOutcome, graphql};
use serde_json::{Value, json};

use super::PullRequestRef;

/// The pull requests one query reads. Each takes about 400 of GitHub's 500,000 nodes for a query.
pub const BATCH: usize = 20;

/// The most ids GitHub's `nodes` query takes.
const NODE_IDS: usize = 100;

const AUTHOR: &str = "author { login __typename }";
const ACTOR: &str = "actor { login __typename }";
const PAGE: &str = "pageInfo { hasNextPage endCursor }";

fn review_comment_fields() -> String {
  format!("{PAGE} nodes {{ id body path line originalLine url createdAt {AUTHOR} }}")
}

fn review_fields() -> String {
  format!("{PAGE} nodes {{ id state body url submittedAt {AUTHOR} }}")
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

fn review_comments_query(reviews: &[String]) -> String {
  format!(
    "query {{ nodes(ids: {}) {{ ... on PullRequestReview {{ id comments(first: 100) {{ {} }} }} }} }}",
    json!(reviews),
    review_comment_fields()
  )
}

/// What one pull request of a batch came back as.
pub enum Read {
  /// The pull request, with every page of its connections and of each review's `comments`.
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
  if let Some(reset) = add_review_comments(run, &mut reads).await {
    return Ok(Batch::RateLimited { reset });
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
  let commit = &mut pull["commits"]["nodes"][0]["commit"];
  if commit["statusCheckRollup"].is_object() {
    let id = commit["id"].as_str().context("the head commit has no id")?.to_string();
    extend_contexts(run, &mut commit["statusCheckRollup"]["contexts"], &id).await?;
  }
  Ok(())
}

/// The first page of one review's inline comments, or why it could not be read.
type FirstPage = Result<Value, String>;

/// Gives each review of the found pull requests its `comments` connection. A pull request with a review whose comments
/// could not be read becomes `Read::Failed`: news it delivered without them would be recorded as read. Returns the
/// reset time when a rate limit refused the comments query.
async fn add_review_comments<Run, Fut>(run: &Run, reads: &mut [Read]) -> Option<i64>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let reviews: Vec<String> = reads
    .iter()
    .filter_map(|read| match read {
      Read::Found(pull) => pull["reviews"]["nodes"].as_array(),
      Read::NotFound | Read::Failed(_) => None,
    })
    .flatten()
    .filter_map(|review| review["id"].as_str().map(str::to_string))
    .collect();
  let mut pages: HashMap<String, FirstPage> = HashMap::new();
  for asked in reviews.chunks(NODE_IDS) {
    match graphql(run, &review_comments_query(asked)).await {
      Ok(GraphOutcome::Body { mut data, errors }) => {
        for node in data["nodes"].as_array_mut().into_iter().flatten() {
          if let Some(id) = node["id"].as_str().map(str::to_string) {
            pages.insert(id, Ok(node["comments"].take()));
          }
        }
        // An error names its review by the index of the asked id. One that names none fails every asked review.
        for error in errors {
          let index = error["path"][1].as_u64().filter(|_| error["path"][0] == "nodes");
          let failed = match index.and_then(|index| asked.get(index as usize)) {
            Some(id) => std::slice::from_ref(id),
            None => asked,
          };
          pages.extend(failed.iter().map(|id| (id.clone(), Err(error.to_string()))));
        }
      }
      Ok(GraphOutcome::RateLimited { reset }) => return Some(reset),
      Err(error) => {
        pages.extend(asked.iter().map(|id| (id.clone(), Err(format!("{error:#}")))));
      }
    }
  }
  for read in reads {
    if let Read::Found(pull) = read
      && let Err(error) = fill_review_comments(run, pull, &pages).await
    {
      *read = Read::Failed(format!("{error:#}"));
    }
  }
  None
}

/// Puts into each review of `pull` its comments from `pages`, with their later pages.
async fn fill_review_comments<Run, Fut>(
  run: &Run,
  pull: &mut Value,
  pages: &HashMap<String, FirstPage>,
) -> anyhow::Result<()>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let reviews = pull["reviews"]["nodes"].as_array_mut().context("reviews has no nodes")?;
  for review in reviews {
    let id = review["id"].as_str().context("a review has no id")?.to_string();
    let mut comments = match pages.get(&id) {
      Some(Ok(comments)) if comments["nodes"].is_array() => comments.clone(),
      Some(Err(error)) => bail!("the comments of review {id} failed: {error}"),
      _ => bail!("the comments query answered no comments for review {id}"),
    };
    extend(run, &mut comments, &id, "PullRequestReview", "comments", "", &review_comment_fields())
      .await?;
    review["comments"] = comments;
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
