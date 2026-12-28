//! The GitHub reads of the landing path and the pull-request poll, run through the host's `gh`.
//!
//! Each read runs `gh api -i`, so the status line and the response headers come back with the body. `gh` exits 1
//! on a 304 and on every 4xx and 5xx, so the status line decides the outcome, never the exit code. A conditional GET
//! answered 304 is `NotModified`; GitHub does not count it against the primary rate limit. A 403 or 429 whose
//! `X-RateLimit-Remaining` is 0 is `RateLimited` at the epoch second its `X-RateLimit-Reset` names, the primary quota's
//! return. A 403 or 429 with a `Retry-After` is `RateLimited` too, a secondary limit that lifts that many seconds after
//! the reply. A GraphQL query can also be refused inside a 200 reply, by the error type `RATE_LIMITED` or `RATE_LIMIT`.
//! Its retry time is the `X-RateLimit-Reset` when no quota remains; otherwise the headers do not describe the refused
//! quota, so it is at most `UNNAMED_QUOTA_WAIT_SECONDS` away. Every other failure is an error. The caller decides what a
//! rate limit means: a poller waits until the reset, a one-shot read ends its turn as waiting.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, bail};
use charliebot_agents::gh_wrapper;
use charliebot_core::gh::GH_PROGRAM;
use charliebot_core::github_rest::{RATE_LIMIT_REMAINING_HEADER, RATE_LIMIT_RESET_HEADER};
use charliebot_core::paths;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::process::Command;

/// The longest one `gh` process may run before it is killed.
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// The longest wait after a GraphQL refusal whose headers do not show the quota as spent.
const UNNAMED_QUOTA_WAIT_SECONDS: i64 = 5 * 60;

/// One finished `gh` process: whether it exited 0, and its stdout and stderr.
pub struct GhOutput {
  pub success: bool,
  pub stdout: Vec<u8>,
  pub stderr: String,
}

/// What one REST read came back as.
#[derive(Debug, PartialEq, Eq)]
pub enum RestOutcome {
  /// The body parsed as JSON, with the response's ETag when GitHub sent one.
  Body { value: Value, etag: Option<String> },
  /// A conditional GET whose body is unchanged since the ETag it sent.
  NotModified,
  /// GitHub refused the read with a rate limit, primary or secondary; the read may be made again at `reset`, an epoch
  /// second.
  RateLimited { reset: i64 },
}

/// What one REST write came back as.
#[derive(Debug)]
pub enum WriteOutcome {
  /// GitHub's answer, whatever its status; the body is null when it is not JSON.
  Answer { status: u16, body: Value },
  /// GitHub refused the write with a rate limit that lifts at `reset`, an epoch second.
  RateLimited { reset: i64 },
}

/// One PUT of `endpoint` with the string `fields`, through `run`.
pub async fn rest_put<Run, Fut>(
  run: &Run,
  endpoint: &str,
  fields: &[(&str, &str)],
) -> anyhow::Result<WriteOutcome>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let mut args = ["api", "-i", "-X", "PUT", endpoint].map(str::to_string).to_vec();
  for (name, value) in fields {
    args.extend(["-f".to_string(), format!("{name}={value}")]);
  }
  let output = run(args).await?;
  let (head, body) = split_response(&output.stdout).with_context(|| {
    format!("gh api {endpoint} printed no HTTP response: {}", output.stderr.trim())
  })?;
  let status =
    status_code(head).with_context(|| format!("gh api {endpoint} printed no HTTP status line"))?;
  if let Some(reset) = rate_limit_reset(endpoint, head, status)? {
    return Ok(WriteOutcome::RateLimited { reset });
  }
  Ok(WriteOutcome::Answer { status, body: serde_json::from_slice(body).unwrap_or(Value::Null) })
}

/// Runs `gh` with `args` in `workdir`. A process that outlives `GH_TIMEOUT` is killed and reported as an error.
pub async fn run_gh(workdir: &Path, args: &[String]) -> anyhow::Result<GhOutput> {
  run_program(Path::new(GH_PROGRAM), workdir, args).await
}

/// [`run_gh`] with the host's own `gh`, never the agent wrapper: the first `gh` on this process's PATH outside the
/// wrapper's directory.
pub async fn run_host_gh(workdir: &Path, args: &[String]) -> anyhow::Result<GhOutput> {
  let path = std::env::var_os("PATH").context("PATH is not set, so there is no host gh")?;
  let host = std::env::split_paths(&path)
    .filter(|dir| !dir.ends_with(gh_wrapper::WRAPPER_REPO_DIR))
    .map(|dir| dir.join(GH_PROGRAM))
    .find(|candidate| {
      std::fs::metadata(candidate).is_ok_and(|meta| paths::metadata_is_executable(&meta))
    })
    .context("no host gh on PATH")?;
  run_program(&host, workdir, args).await
}

async fn run_program(program: &Path, workdir: &Path, args: &[String]) -> anyhow::Result<GhOutput> {
  let mut command = Command::new(program);
  command
    .args(args)
    .current_dir(workdir)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
  let output = match tokio::time::timeout(GH_TIMEOUT, command.output()).await {
    Ok(output) => output.with_context(|| format!("gh {} failed to start", args.join(" ")))?,
    Err(_) => bail!("gh {} timed out after {}s", args.join(" "), GH_TIMEOUT.as_secs()),
  };
  Ok(GhOutput {
    success: output.status.success(),
    stdout: output.stdout,
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  })
}

/// One GET of `endpoint` through `run`, which runs `gh` with the arguments it is given.
///
/// `if_none_match` sends the ETag of an earlier answer, so an unchanged body comes back as `NotModified`.
pub async fn rest_get<Run, Fut>(
  run: &Run,
  endpoint: &str,
  if_none_match: Option<&str>,
) -> anyhow::Result<RestOutcome>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let mut args = vec!["api".to_string(), "-i".to_string()];
  if let Some(etag) = if_none_match {
    args.push("-H".to_string());
    args.push(format!("If-None-Match: {etag}"));
  }
  args.push(endpoint.to_string());
  let output = run(args).await?;
  outcome(endpoint, output)
}

/// What one GraphQL query came back as.
#[derive(Debug, PartialEq)]
pub enum GraphOutcome {
  /// The reply's `data`, with its `errors` (empty when the query had none).
  Body { data: Value, errors: Vec<Value> },
  /// GitHub refused the query with a rate limit; it may be made again at `reset`, an epoch second.
  RateLimited { reset: i64 },
}

/// One GraphQL query through `run`. GitHub answers a failed field inside a 200 reply, so the reply's `errors` come back
/// with its data; a reply with errors and no data is an error.
pub async fn graphql<Run, Fut>(run: &Run, query: &str) -> anyhow::Result<GraphOutcome>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let args = ["api", "-i", "graphql", "-f", &format!("query={query}")].map(str::to_string);
  let output = run(args.to_vec()).await?;
  let (head, body) = split_response(&output.stdout).with_context(|| {
    format!("gh api graphql printed no HTTP response: {}", output.stderr.trim())
  })?;
  let status = status_code(head).context("gh api graphql printed no HTTP status line")?;
  if let Some(reset) = rate_limit_reset("graphql", head, status)? {
    return Ok(GraphOutcome::RateLimited { reset });
  }
  if !(200..=299).contains(&status) {
    bail!("gh api graphql answered HTTP {status}: {}", output.stderr.trim());
  }
  let mut reply: Value =
    serde_json::from_slice(body).context("gh api graphql printed a body that is not JSON")?;
  let errors = reply["errors"].as_array().cloned().unwrap_or_default();
  if errors.iter().any(|error| error["type"] == "RATE_LIMITED" || error["type"] == "RATE_LIMIT") {
    return Ok(GraphOutcome::RateLimited { reset: refused_query_reset(head)? });
  }
  let data = reply["data"].take();
  if !data.is_object() {
    bail!("gh api graphql answered no data: {}", Value::Array(errors));
  }
  Ok(GraphOutcome::Body { data, errors })
}

/// The retry time of a GraphQL query refused inside a 200 reply, never before now.
fn refused_query_reset(head: &str) -> anyhow::Result<i64> {
  let named =
    header(head, RATE_LIMIT_RESET_HEADER)
      .map(|reset| reset.parse::<i64>())
      .transpose()
      .context("gh api graphql answered an X-RateLimit-Reset that is not an epoch second")?;
  let now = OffsetDateTime::now_utc().unix_timestamp();
  let reset = if header(head, RATE_LIMIT_REMAINING_HEADER).as_deref() == Some("0") {
    named.context("gh api graphql answered a rate limit with no X-RateLimit-Reset")?
  } else {
    let soon = now + UNNAMED_QUOTA_WAIT_SECONDS;
    named.map_or(soon, |named| named.min(soon))
  };
  Ok(reset.max(now))
}

/// The reset time of a rate-limit reply, primary or secondary; None for any other reply.
fn rate_limit_reset(endpoint: &str, head: &str, status: u16) -> anyhow::Result<Option<i64>> {
  if !matches!(status, 403 | 429) {
    return Ok(None);
  }
  if header(head, RATE_LIMIT_REMAINING_HEADER).as_deref() == Some("0") {
    let reset = header(head, RATE_LIMIT_RESET_HEADER)
      .with_context(|| {
        format!("gh api {endpoint} answered a rate-limit {status} with no X-RateLimit-Reset")
      })?
      .parse::<i64>()
      .with_context(|| {
        format!("gh api {endpoint} answered an X-RateLimit-Reset that is not an epoch second")
      })?;
    return Ok(Some(reset));
  }
  if header(head, "retry-after").is_some() {
    return Ok(Some(secondary_reset(endpoint, head)?));
  }
  Ok(None)
}

/// The bodies one poller read, each with the ETag GitHub sent with it, keyed by endpoint. A repeated read of an endpoint
/// sends its ETag, so an unchanged body answers 304 and the poller reads the body it kept; GitHub does not count that
/// answer against the primary rate limit. The cache lives as long as its poller, so it holds no state across processes.
#[derive(Default)]
pub struct EtagCache {
  held: Mutex<BTreeMap<String, (String, Value)>>,
}

/// What a cached GET came back as.
#[derive(Debug, PartialEq, Eq)]
pub enum CachedRead {
  /// The body: GitHub's new one, or the kept one when the answer was 304.
  Body(Value),
  /// GitHub's rate limit holds the read until `reset`, an epoch second.
  RateLimited { reset: i64 },
}

/// One GET of `endpoint` through `cache`. An endpoint that `cache` holds is sent with its ETag; an answer with no ETag
/// drops the kept body, so no later read can send a stale ETag.
pub async fn cached_get<Run, Fut>(
  run: &Run,
  cache: &EtagCache,
  endpoint: &str,
) -> anyhow::Result<CachedRead>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let held = cache.held.lock().expect("the ETag cache lock").get(endpoint).cloned();
  match rest_get(run, endpoint, held.as_ref().map(|(etag, _)| etag.as_str())).await? {
    RestOutcome::Body { value, etag } => {
      let mut held = cache.held.lock().expect("the ETag cache lock");
      match etag {
        Some(etag) => held.insert(endpoint.to_string(), (etag, value.clone())),
        None => held.remove(endpoint),
      };
      Ok(CachedRead::Body(value))
    }
    RestOutcome::NotModified => {
      let (_, value) = held
        .with_context(|| format!("gh api {endpoint} answered 304 to a GET that sent no ETag"))?;
      Ok(CachedRead::Body(value))
    }
    RestOutcome::RateLimited { reset } => Ok(CachedRead::RateLimited { reset }),
  }
}

/// The outcome of one finished `gh api -i` call. A response with no HTTP status line is an error that carries
/// gh's stderr.
fn outcome(endpoint: &str, output: GhOutput) -> anyhow::Result<RestOutcome> {
  let (head, body) = split_response(&output.stdout).with_context(|| {
    format!("gh api {endpoint} printed no HTTP response: {}", output.stderr.trim())
  })?;
  let status =
    status_code(head).with_context(|| format!("gh api {endpoint} printed no HTTP status line"))?;
  if let Some(reset) = rate_limit_reset(endpoint, head, status)? {
    return Ok(RestOutcome::RateLimited { reset });
  }
  match status {
    200..=299 => {
      let value = serde_json::from_slice(body)
        .with_context(|| format!("gh api {endpoint} printed a body that is not JSON"))?;
      Ok(RestOutcome::Body { value, etag: header(head, "etag") })
    }
    304 => Ok(RestOutcome::NotModified),
    _ => bail!("gh api {endpoint} answered HTTP {status}: {}", output.stderr.trim()),
  }
}

/// The epoch second that a secondary limit lifts at: `Retry-After` seconds after the reply.
fn secondary_reset(endpoint: &str, head: &str) -> anyhow::Result<i64> {
  let retry_after =
    header(head, "retry-after").with_context(|| format!("gh api {endpoint} has no Retry-After"))?;
  let seconds = retry_after.parse::<i64>().with_context(|| {
    format!("gh api {endpoint} answered a Retry-After that is not a number of seconds")
  })?;
  Ok(OffsetDateTime::now_utc().unix_timestamp() + seconds)
}

/// The header block and the body of a `gh api -i` stdout, split at the first blank line.
fn split_response(raw: &[u8]) -> Option<(&str, &[u8])> {
  let (end, skip) = match find(raw, b"\r\n\r\n") {
    Some(index) => (index, 4),
    None => (find(raw, b"\n\n")?, 2),
  };
  let head = std::str::from_utf8(&raw[..end]).ok()?;
  Some((head, &raw[end + skip..]))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
  haystack.windows(needle.len()).position(|window| window == needle)
}

/// The three-digit code of a status line such as `HTTP/2.0 403 Forbidden`.
fn status_code(head: &str) -> Option<u16> {
  head.lines().next()?.split_whitespace().nth(1)?.parse().ok()
}

/// The value of the first header named `name` (case-insensitive), trimmed.
fn header(head: &str, name: &str) -> Option<String> {
  head.lines().skip(1).find_map(|line| {
    let (key, value) = line.split_once(':')?;
    key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
  })
}

#[cfg(test)]
mod tests {
  use std::cell::RefCell;
  use std::collections::VecDeque;
  use std::time::SystemTime;

  use super::*;
  use serde_json::json;

  fn reply(
    status_line: &str,
    headers: &[&str],
    body: &str,
    stderr: &str,
    success: bool,
  ) -> GhOutput {
    let mut stdout = format!("{status_line}\r\n");
    for header in headers {
      stdout.push_str(header);
      stdout.push_str("\r\n");
    }
    stdout.push_str("\r\n");
    stdout.push_str(body);
    GhOutput { success, stdout: stdout.into_bytes(), stderr: stderr.to_string() }
  }

  /// Runs `rest_get` against a script of replies, one per call, and returns the outcome with each call's arguments.
  async fn scripted_get(
    replies: Vec<GhOutput>,
    if_none_match: Option<&str>,
  ) -> (anyhow::Result<RestOutcome>, Vec<Vec<String>>) {
    let script = RefCell::new(VecDeque::from(replies));
    let calls = RefCell::new(Vec::new());
    let run = |args: Vec<String>| {
      calls.borrow_mut().push(args);
      let next = script.borrow_mut().pop_front().expect("the script has a reply for each call");
      std::future::ready(Ok(next))
    };
    let outcome = rest_get(&run, "repos/acme/widgets/commits/abc/status", if_none_match).await;
    (outcome, calls.into_inner())
  }

  #[tokio::test]
  async fn a_200_reply_is_its_json_body_with_its_etag() {
    let body = json!({"total_count": 0}).to_string();
    let (outcome, _) =
      scripted_get(vec![reply("HTTP/2.0 200 OK", &["Etag: \"abc\""], &body, "", true)], None).await;
    assert_eq!(
      outcome.unwrap(),
      RestOutcome::Body { value: json!({"total_count": 0}), etag: Some("\"abc\"".to_string()) }
    );
  }

  #[tokio::test]
  async fn a_304_is_not_modified_even_though_gh_exits_one() {
    let (outcome, calls) = scripted_get(
      vec![reply("HTTP/2.0 304 Not Modified", &[], "", "gh: HTTP 304", false)],
      Some("\"abc\""),
    )
    .await;
    assert_eq!(outcome.unwrap(), RestOutcome::NotModified);
    assert_eq!(
      calls[0],
      ["api", "-i", "-H", "If-None-Match: \"abc\"", "repos/acme/widgets/commits/abc/status"],
      "the conditional GET sends the ETag it was given"
    );
  }

  #[tokio::test]
  async fn a_rate_limit_403_names_its_reset_time() {
    let (outcome, _) = scripted_get(
      vec![reply(
        "HTTP/2.0 403 Forbidden",
        &["X-RateLimit-Remaining: 0", "X-RateLimit-Reset: 1795719077"],
        "{\"message\":\"API rate limit exceeded\"}",
        "gh: API rate limit exceeded (HTTP 403)",
        false,
      )],
      None,
    )
    .await;
    assert_eq!(outcome.unwrap(), RestOutcome::RateLimited { reset: 1_795_719_077 });
  }

  #[tokio::test]
  async fn a_403_without_an_exhausted_quota_is_an_error_not_a_rate_limit() {
    let (outcome, _) = scripted_get(
      vec![reply(
        "HTTP/2.0 403 Forbidden",
        &["X-RateLimit-Remaining: 4999", "X-RateLimit-Reset: 1795719077"],
        "{\"message\":\"Resource not accessible by integration\"}",
        "gh: Resource not accessible by integration (HTTP 403)",
        false,
      )],
      None,
    )
    .await;
    let error = outcome.unwrap_err().to_string();
    assert!(error.contains("answered HTTP 403"), "{error}");
    assert!(error.contains("Resource not accessible"), "{error}");
  }

  /// The current epoch second, the form a `Retry-After` reset is compared in.
  fn epoch_now() -> i64 {
    SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .expect("the clock is after the epoch")
      .as_secs()
      .try_into()
      .expect("the epoch second fits an i64")
  }

  #[tokio::test]
  async fn a_secondary_limit_429_resets_after_its_retry_after() {
    let before = epoch_now();
    let (outcome, _) = scripted_get(
      vec![reply(
        "HTTP/2.0 429 Too Many Requests",
        &["Retry-After: 60"],
        "{\"message\":\"You have exceeded a secondary rate limit.\"}",
        "gh: You have exceeded a secondary rate limit (HTTP 429)",
        false,
      )],
      None,
    )
    .await;
    let RestOutcome::RateLimited { reset } = outcome.unwrap() else {
      panic!("a secondary limit is a rate limit");
    };
    let after = epoch_now();
    assert!(
      (before + 60..=after + 60).contains(&reset),
      "reset {reset} is the Retry-After past the reply"
    );
  }

  #[tokio::test]
  async fn a_secondary_limit_403_resets_after_its_retry_after() {
    let before = epoch_now();
    let (outcome, _) = scripted_get(
      vec![reply(
        "HTTP/2.0 403 Forbidden",
        &["Retry-After: 30"],
        "{\"message\":\"You have exceeded a secondary rate limit.\"}",
        "gh: You have exceeded a secondary rate limit (HTTP 403)",
        false,
      )],
      None,
    )
    .await;
    let RestOutcome::RateLimited { reset } = outcome.unwrap() else {
      panic!("a secondary limit is a rate limit");
    };
    let after = epoch_now();
    assert!(
      (before + 30..=after + 30).contains(&reset),
      "reset {reset} is the Retry-After past the reply"
    );
  }

  #[tokio::test]
  async fn a_server_error_is_an_error() {
    let bad_gateway = reply("HTTP/2.0 502 Bad Gateway", &[], "", "gh: Bad Gateway", false);
    let (outcome, _) = scripted_get(vec![bad_gateway], None).await;
    assert!(outcome.unwrap_err().to_string().contains("answered HTTP 502"));
  }

  #[tokio::test]
  async fn a_rate_limit_403_without_a_reset_header_is_an_error() {
    let (outcome, _) = scripted_get(
      vec![reply(
        "HTTP/2.0 403 Forbidden",
        &["X-RateLimit-Remaining: 0"],
        "{}",
        "gh: forbidden (HTTP 403)",
        false,
      )],
      None,
    )
    .await;
    assert!(outcome.unwrap_err().to_string().contains("no X-RateLimit-Reset"));
  }

  async fn scripted_graphql(headers: &[&str], error_type: &str) -> anyhow::Result<GraphOutcome> {
    let body = json!({"errors": [{
      "type": error_type,
      "code": "graphql_rate_limit",
      "message": "API rate limit already exceeded for user ID 1."
    }]})
    .to_string();
    let run = |_args: Vec<String>| {
      std::future::ready(Ok(reply("HTTP/2.0 200 OK", headers, &body, "", false)))
    };
    graphql(&run, "query { viewer { login } }").await
  }

  async fn refused_reset(headers: &[&str], error_type: &str) -> i64 {
    match scripted_graphql(headers, error_type).await.unwrap() {
      GraphOutcome::RateLimited { reset } => reset,
      other => panic!("not a rate limit: {other:?}"),
    }
  }

  #[tokio::test]
  async fn a_graphql_refusal_with_quota_left_in_the_headers_retries_within_five_minutes() {
    let far = format!("X-RateLimit-Reset: {}", epoch_now() + 3600);
    for error_type in ["RATE_LIMIT", "RATE_LIMITED"] {
      let before = epoch_now();
      let reset = refused_reset(&["X-RateLimit-Remaining: 3800", &far], error_type).await;
      assert!((before + 300..=epoch_now() + 300).contains(&reset), "{error_type}: {reset}");
    }
    let near = epoch_now() + 60;
    let headers = ["X-RateLimit-Remaining: 3800", &format!("X-RateLimit-Reset: {near}")];
    assert_eq!(refused_reset(&headers, "RATE_LIMIT").await, near);
  }

  #[tokio::test]
  async fn a_graphql_refusal_with_no_quota_left_retries_at_the_header_reset() {
    let far = epoch_now() + 3600;
    let headers = ["X-RateLimit-Remaining: 0", &format!("X-RateLimit-Reset: {far}")];
    assert_eq!(refused_reset(&headers, "RATE_LIMIT").await, far);
  }

  #[tokio::test]
  async fn a_graphql_refusal_with_no_quota_headers_retries_in_five_minutes() {
    let before = epoch_now();
    let reset = refused_reset(&[], "RATE_LIMIT").await;
    assert!((before + 300..=epoch_now() + 300).contains(&reset), "{reset}");
  }

  #[tokio::test]
  async fn another_graphql_error_type_with_no_data_is_an_error() {
    let error = scripted_graphql(&[], "INTERNAL").await.unwrap_err().to_string();
    assert!(error.contains("answered no data"), "{error}");
  }

  #[tokio::test]
  async fn a_failure_with_no_http_response_carries_gh_stderr() {
    let run = |_args: Vec<String>| {
      std::future::ready(Ok(GhOutput {
        success: false,
        stdout: Vec::new(),
        stderr: "gh: could not resolve host".to_string(),
      }))
    };
    let error = rest_get(&run, "repos/o/r", None).await.unwrap_err().to_string();
    assert!(error.contains("could not resolve host"), "{error}");
  }
}
