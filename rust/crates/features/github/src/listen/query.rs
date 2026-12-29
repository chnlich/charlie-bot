//! The GraphQL reads of the poll: one query for a batch of pull requests, one for the inline comments of the reviews
//! the batch holds, and the follow-up queries for a connection that holds more than one page of 100 items.
//!
//! GitHub prices a query by the requests its connections could need. Comments nested under the reviews of a pull request
//! count one request for each of the 100 possible reviews, so the second query asks for the existing reviews alone.

use std::collections::HashMap;

use anyhow::{Context, Error, Result, bail, ensure};
use charliebot_tasks::github_api::{GhOutput, GraphOutcome, graphql};
use serde_json::{Value, json};

use super::PullRequestRef;

/// The pull requests one query reads. Each takes about 400 of GitHub's 500,000 nodes for a query.
pub const BATCH: usize = 20;

/// The most ids GitHub's `nodes` query takes.
const NODE_IDS: usize = 100;

const TIMELINE: &str = "timelineItems";

// The fields of one item of each connection.
const REVIEW: &str = "id state body url submittedAt author { login __typename }";
const REVIEW_COMMENT: &str =
  "id body path line originalLine url createdAt author { login __typename }";
const COMMENT: &str = "id body url createdAt author { login __typename }";
const CHECK: &str = "__typename ... on CheckRun { id name conclusion completedAt detailsUrl } \
  ... on StatusContext { id context state createdAt targetUrl }";
const EVENT: &str = "__typename ... on MergedEvent { id createdAt actor { login __typename } } \
  ... on ClosedEvent { id createdAt actor { login __typename } }";

/// One page of `connection` with the fields `item` of each item: the page after the cursor `after`, or the first for
/// null.
fn page(connection: &str, after: &Value, item: &str) -> String {
  let types = if connection == TIMELINE { ", itemTypes: [MERGED_EVENT, CLOSED_EVENT]" } else { "" };
  format!(
    "{connection}(first: 100, after: {after}{types}) \
     {{ pageInfo {{ hasNextPage endCursor }} nodes {{ {item} }} }}"
  )
}

fn batch_query(pulls: &[PullRequestRef]) -> String {
  let first = |connection, item| page(connection, &Value::Null, item);
  let fragment = format!(
    "fragment P on PullRequest {{ id title url state mergedAt closedAt mergeable headRefOid baseRefOid baseRefName \
     {} {} {} commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ id {} }} }} }} }} }}",
    first("reviews", REVIEW),
    first("comments", COMMENT),
    first(TIMELINE, EVENT),
    first("contexts", CHECK),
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
pub async fn read(
  run: &impl AsyncFn(Vec<String>) -> Result<GhOutput>,
  pulls: &[PullRequestRef],
) -> Result<Batch> {
  let (mut data, errors) = match graphql(run, &batch_query(pulls)).await? {
    GraphOutcome::Body { data, errors } => (data, errors),
    GraphOutcome::RateLimited { reset } => return Ok(Batch::RateLimited { reset }),
  };
  if let Some(error) = errors.iter().find(|error| !error["path"][0].is_string()) {
    bail!("the pull-request query failed: {error}");
  }
  let viewer =
    data["viewer"]["login"].as_str().context("the query answered no viewer login")?.to_string();
  let mut reads = Vec::with_capacity(pulls.len());
  for index in 0..pulls.len() {
    let alias = format!("p{index}");
    let failed: Vec<&Value> = errors.iter().filter(|error| error["path"][0] == alias).collect();
    reads.push(if let Some(first) = failed.first() {
      let missing = failed.iter().all(|error| error["type"] == "NOT_FOUND");
      if missing { Read::NotFound } else { Read::Failed(first.to_string()) }
    } else {
      let mut pull = data[&alias]["pullRequest"].take();
      match complete(run, &mut pull).await {
        Ok(()) => Read::Found(Box::new(pull)),
        Err(error) => Read::Failed(format!("{error:#}")),
      }
    });
  }
  if let Some(reset) = add_review_comments(run, &mut reads).await {
    return Ok(Batch::RateLimited { reset });
  }
  Ok(Batch::Reads { viewer, reads })
}

/// Reads the later pages of every connection of `pull` that holds more than one.
async fn complete(
  run: &impl AsyncFn(Vec<String>) -> Result<GhOutput>,
  pull: &mut Value,
) -> Result<()> {
  ensure!(pull.is_object(), "the query answered no pull request and no error");
  for (connection, item) in [("reviews", REVIEW), ("comments", COMMENT), (TIMELINE, EVENT)] {
    later_pages(run, pull, "PullRequest", connection, item).await?;
  }
  if let Some(rollup) = pull.pointer_mut("/commits/nodes/0/commit/statusCheckRollup") {
    later_pages(run, rollup, "StatusCheckRollup", "contexts", CHECK).await?;
  }
  Ok(())
}

/// Gives each review of the found pull requests its `comments` connection. A pull request with a review whose comments
/// could not be read becomes `Read::Failed`: news it delivered without them would be recorded as read. Returns the
/// reset time when a rate limit refused the comments query.
async fn add_review_comments(
  run: &impl AsyncFn(Vec<String>) -> Result<GhOutput>,
  reads: &mut [Read],
) -> Option<i64> {
  let reviews: Vec<String> = reads
    .iter()
    .filter_map(|read| match read {
      Read::Found(pull) => pull["reviews"]["nodes"].as_array(),
      Read::NotFound | Read::Failed(_) => None,
    })
    .flatten()
    .filter_map(|review| review["id"].as_str().map(str::to_string))
    .collect();
  // The first page of each review's comments, or why it could not be read.
  let mut pages: HashMap<String, Result<Value, String>> = HashMap::new();
  for asked in reviews.chunks(NODE_IDS) {
    let query = format!(
      "query {{ nodes(ids: {}) {{ ... on PullRequestReview {{ id {} }} }} }}",
      json!(asked),
      page("comments", &Value::Null, REVIEW_COMMENT)
    );
    let (mut data, errors) = match graphql(run, &query).await {
      Ok(GraphOutcome::Body { data, errors }) => (data, errors),
      Ok(GraphOutcome::RateLimited { reset }) => return Some(reset),
      Err(error) => (Value::Null, vec![json!(format!("{error:#}"))]),
    };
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
async fn fill_review_comments(
  run: &impl AsyncFn(Vec<String>) -> Result<GhOutput>,
  pull: &mut Value,
  pages: &HashMap<String, Result<Value, String>>,
) -> Result<()> {
  for review in pull["reviews"]["nodes"].as_array_mut().context("reviews has no nodes")? {
    let first = review["id"].as_str().and_then(|id| pages.get(id)).cloned();
    let first = first.context("the comments query left out a review")?.map_err(Error::msg)?;
    ensure!(first["nodes"].is_array(), "the comments query answered no comments for a review");
    review["comments"] = first;
    later_pages(run, review, "PullRequestReview", "comments", REVIEW_COMMENT).await?;
  }
  Ok(())
}

/// Appends the later pages of `connection` to `node`, a GitHub object of the type `kind` that carries its `id`.
async fn later_pages(
  run: &impl AsyncFn(Vec<String>) -> Result<GhOutput>,
  node: &mut Value,
  kind: &str,
  connection: &str,
  item: &str,
) -> Result<()> {
  let id = node["id"].clone();
  let target = &mut node[connection];
  while target["pageInfo"]["hasNextPage"] == true {
    let page = page(connection, &target["pageInfo"]["endCursor"], item);
    let query = format!("query {{ node(id: {id}) {{ ... on {kind} {{ {page} }} }} }}");
    let GraphOutcome::Body { mut data, errors } = graphql(run, &query).await? else {
      bail!("a rate limit stopped a later page");
    };
    if !errors.is_empty() {
      bail!("a later page failed: {}", Value::Array(errors));
    }
    let mut later = data["node"][connection].take();
    let added = later["nodes"].as_array_mut().context("a later page has no nodes")?;
    target["nodes"].as_array_mut().context("a connection has no nodes")?.append(added);
    target["pageInfo"] = later["pageInfo"].take();
  }
  Ok(())
}
