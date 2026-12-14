//! The per-request `sudo` routes and the lifecycle of each request.
//!
//! A request moves `pending` to `running` to `done` or `failed` when the operator approves it. It moves to `rejected`
//! when the operator rejects it, to `expired` when no decision comes within the TTL, and to `interrupted` when the server
//! restarts while it runs. Each transition is written under the request's lock, and each one that ends a request wakes
//! the originating session with one system message. The record is written before the message, so a transition that
//! another path has already made is never announced twice.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as RoutePath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_compat::host_auth_page::sudo_request_link;
use charliebot_compat::responses;
use charliebot_compat::routing::{post_only, refuse_other_methods};
use charliebot_core::config::{HOST_AUTH_SECTION_KEY, HostAuthConfig};
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::caller::resolve_caller;
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_SYSTEM};
use charliebot_tasks::dispatch::Dispatcher;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use crate::attention::RowState;
use crate::config::browser_logins;
use crate::host_auth;
use crate::rows;
use crate::sudo_exec::{self, Outcome, ZeroizingBytes};
use crate::sudo_lock as lock;
use crate::sudo_request::{
  CreateRequest, SUDO_REQUEST_TTL_SEC, Status, SudoRecord, is_valid_id, new_id, new_record, rfc3339,
};
use crate::sudo_store as store;
use crate::timestamps;

/// The collection path: `GET` lists the requests and `POST` creates one.
pub const REQUESTS_PATH: &str = "/api/host-auth/sudo-requests";
/// The sender name on every session message the lifecycle writes.
const SENDER: &str = "host-auth";
/// How long a finished request stays in the list, in seconds.
const RECENT_SEC: i64 = 24 * 3600;
/// How long a finished request's file is kept, in seconds.
const RETAIN_SEC: i64 = 7 * 24 * 3600;

/// Runs one approved command as a record's host and password, and returns what it printed and its exit code. The
/// production executor is `run_sudo`; a test passes its own.
pub type RunFn = fn(SudoRecord, ZeroizingBytes) -> BoxFuture<'static, anyhow::Result<Outcome>>;

/// The sudo routes, registered with the application feature context as shared state.
pub fn routes(features: &Arc<FeatureContext>, dispatch: &Arc<Dispatcher>) -> Router {
  routes_with_runner(features, dispatch, run_sudo)
}

fn routes_with_runner(
  features: &Arc<FeatureContext>,
  dispatch: &Arc<Dispatcher>,
  run: RunFn,
) -> Router {
  Router::new()
    .route(REQUESTS_PATH, refuse_other_methods(axum::routing::get(list).post(create), "GET, POST"))
    .route("/api/host-auth/sudo-requests/{id}/approve", post_only(approve))
    .route("/api/host-auth/sudo-requests/{id}/reject", post_only(reject))
    .with_state(SudoApiState {
      features: Arc::clone(features),
      dispatch: Arc::clone(dispatch),
      run,
    })
}

/// The paths the sudo routes answer, for the trailing-slash redirect.
pub fn matches(path: &str) -> bool {
  let path = path.strip_suffix('/').unwrap_or(path);
  path == REQUESTS_PATH || id_action(path).is_some()
}

/// The request id and the action of `/api/host-auth/sudo-requests/{id}/<action>`.
fn id_action(path: &str) -> Option<(&str, &str)> {
  let rest = path.strip_prefix(REQUESTS_PATH)?.strip_prefix('/')?;
  let (id, action) = rest.split_once('/')?;
  (matches!(action, "approve" | "reject") && !id.is_empty()).then_some((id, action))
}

#[derive(Clone)]
struct SudoApiState {
  features: Arc<FeatureContext>,
  dispatch: Arc<Dispatcher>,
  run: RunFn,
}

fn home() -> anyhow::Result<PathBuf> {
  Ok(charliebot_core::home::charliebot_home_dir()?)
}

fn failure(error: anyhow::Error) -> Response {
  responses::internal_error("RuntimeError", format!("{error:#}"))
}

fn refused(status: StatusCode, detail: &str) -> Response {
  responses::http_exception_with_detail(status, detail)
}

fn status_word(status: Status) -> &'static str {
  match status {
    Status::Pending => "pending",
    Status::Running => "running",
    Status::Done => "done",
    Status::Failed => "failed",
    Status::Rejected => "rejected",
    Status::Expired => "expired",
    Status::Interrupted => "interrupted",
  }
}

/// Whether the record's TTL has run out at `now`.
fn is_due(record: &SudoRecord, now: OffsetDateTime) -> anyhow::Result<bool> {
  Ok(timestamps::parse(&record.expires_at)? <= now)
}

/// Whether the record holds the operator's decision at `now`: it is pending and its TTL has not run out.
fn is_open(record: &SudoRecord, now: OffsetDateTime) -> anyhow::Result<bool> {
  Ok(record.status == Status::Pending && !is_due(record, now)?)
}

/// `POST /api/host-auth/sudo-requests`: records one pending request for the caller's own session. The operator may name
/// any existing session.
async fn create(State(state): State<SudoApiState>, headers: HeaderMap, body: Bytes) -> Response {
  let features = &state.features;
  let caller = match resolve_caller(&headers, features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let request: CreateRequest = match serde_json::from_slice(&body) {
    Ok(request) => request,
    Err(error) => {
      return refused(StatusCode::BAD_REQUEST, &format!("the request body is invalid: {error}"));
    }
  };
  if caller.claims().is_some_and(|claims| claims.session_id != request.session_id) {
    return refused(StatusCode::FORBIDDEN, "the run token belongs to another session");
  }
  match features.store.get_session(&request.session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL),
    Err(error) => return failure(error.into()),
  }
  let settings = match host_auth_settings(features) {
    Ok(settings) => settings,
    Err(error) => return failure(error),
  };
  let record = match new_record(request, &settings, timestamps::utc_now(), new_id()) {
    Ok(record) => record,
    Err(detail) => return refused(StatusCode::BAD_REQUEST, &detail),
  };
  if let Err(error) = home().and_then(|home| store::write(&home, &record)) {
    return failure(error);
  }
  responses::json(
    StatusCode::CREATED,
    &json!({
      "id": record.id,
      "sha256": record.sha256,
      "status": record.status,
      "timeout_sec": record.timeout_sec,
      "expires_at": record.expires_at,
      "url": sudo_request_link(&record.id),
    }),
  )
}

fn host_auth_settings(features: &FeatureContext) -> anyhow::Result<HostAuthConfig> {
  let cfg = features.config.get()?;
  Ok(cfg.section::<HostAuthConfig>(HOST_AUTH_SECTION_KEY).clone())
}

#[derive(Deserialize)]
struct ListQuery {
  session_id: Option<String>,
}

/// `GET /api/host-auth/sudo-requests`: the active requests and the ones that ended within 24 hours, newest first. An
/// agent sees only its own session, and a foreign `session_id` is refused.
async fn list(
  State(state): State<SudoApiState>,
  headers: HeaderMap,
  Query(query): Query<ListQuery>,
) -> Response {
  let features = &state.features;
  let caller = match resolve_caller(&headers, features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let session = match caller.claims() {
    Some(claims) => match query.session_id {
      Some(requested) if requested != claims.session_id => {
        return refused(
          StatusCode::FORBIDDEN,
          "an agent run lists only its own session's requests",
        );
      }
      _ => Some(claims.session_id.clone()),
    },
    None => query.session_id,
  };
  let home = match home() {
    Ok(home) => home,
    Err(error) => return failure(error),
  };
  if let Err(error) = expire_due_in(features, &state.dispatch, &home).await {
    return failure(error);
  }
  match visible(&home, session.as_deref(), timestamps::utc_now()) {
    Ok(records) => responses::json(StatusCode::OK, &json!({ "requests": records })),
    Err(error) => failure(error),
  }
}

/// The records a listing shows: every active request, and the finished ones that ended within 24 hours. A finished
/// request older than 7 days is deleted. Newest first.
fn visible(
  home: &Path,
  session: Option<&str>,
  now: OffsetDateTime,
) -> anyhow::Result<Vec<SudoRecord>> {
  let mut shown = Vec::new();
  for record in store::list(home)? {
    if !record.status.is_active() {
      let ended =
        timestamps::parse(record.finished_at.as_deref().unwrap_or(record.created_at.as_str()))?;
      let age = (now - ended).whole_seconds();
      if age > RETAIN_SEC {
        store::remove(home, &record.id)?;
        continue;
      }
      if age > RECENT_SEC {
        continue;
      }
    }
    if session.is_some_and(|session| session != record.session_id) {
      continue;
    }
    shown.push((timestamps::parse(&record.created_at)?, record));
  }
  shown.sort_by_key(|(created, _)| Reverse(*created));
  Ok(shown.into_iter().map(|(_, record)| record).collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveBody {
  password: ZeroizingBytes,
  expected_sha256: String,
}

/// `POST /api/host-auth/sudo-requests/{id}/approve`: the operator's decision. The password is kept verbatim. The request
/// is marked `running` on disk, the command starts in a spawned task, and the answer is `202` with the running record.
async fn approve(
  State(state): State<SudoApiState>,
  RoutePath(id): RoutePath<String>,
  headers: HeaderMap,
  body: Bytes,
) -> Response {
  let features = &state.features;
  let caller = match resolve_caller(&headers, features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  if !caller.is_operator() {
    return refused(
      StatusCode::FORBIDDEN,
      "approving a sudo request requires operator credentials",
    );
  }
  let body: ApproveBody = match serde_json::from_slice(&body) {
    Ok(body) => body,
    Err(error) => {
      return refused(StatusCode::BAD_REQUEST, &format!("the request body is invalid: {error}"));
    }
  };
  if body.password.as_bytes().is_empty()
    || body.password.as_bytes().contains(&b'\n')
    || body.password.as_bytes().contains(&b'\r')
    || body.password.as_bytes().contains(&0)
  {
    return refused(
      StatusCode::BAD_REQUEST,
      "the password is empty or holds a line break or a NUL byte",
    );
  }
  if !is_valid_id(&id) {
    return refused(StatusCode::NOT_FOUND, "no such sudo request");
  }
  let home = match home() {
    Ok(home) => home,
    Err(error) => return failure(error),
  };
  match start_execution(
    features,
    &state.dispatch,
    &home,
    &id,
    body.password,
    &body.expected_sha256,
    state.run,
  )
  .await
  {
    Ok(Ok(record)) => responses::json(StatusCode::ACCEPTED, &json!(record)),
    Ok(Err(response)) => response,
    Err(error) => failure(error),
  }
}

/// The approval under the request's lock: the checks, the `running` write, and the spawned executor. The inner error is
/// the refusal to send back.
async fn start_execution(
  features: &Arc<FeatureContext>,
  dispatch: &Arc<Dispatcher>,
  home: &Path,
  id: &str,
  password: ZeroizingBytes,
  expected_sha256: &str,
  run: RunFn,
) -> anyhow::Result<Result<SudoRecord, Response>> {
  let _guard = lock::acquire(id).await;
  let Some(mut record) = store::read(home, id)? else {
    return Ok(Err(refused(StatusCode::NOT_FOUND, "no such sudo request")));
  };
  if record.status != Status::Pending {
    return Ok(Err(refused(
      StatusCode::CONFLICT,
      &format!("request {id} is {}", status_word(record.status)),
    )));
  }
  let now = timestamps::utc_now();
  if is_due(&record, now)? {
    expire_locked(features, dispatch, home, &mut record, now).await;
    return Ok(Err(refused(StatusCode::CONFLICT, &format!("request {id} is expired"))));
  }
  if record.sha256 != expected_sha256 {
    return Ok(Err(refused(
      StatusCode::CONFLICT,
      "the command no longer matches the fingerprint that was shown",
    )));
  }
  record.status = Status::Running;
  record.decided_at = Some(rfc3339(now));
  store::write(home, &record)?;
  let started = record.clone();
  tokio::spawn(execute(
    Arc::clone(features),
    Arc::clone(dispatch),
    home.to_path_buf(),
    record,
    password,
    run,
  ));
  Ok(Ok(started))
}

/// The production executor: the command runs as root on the record's host, through the channel that `sudo_exec` picks.
fn run_sudo(
  record: SudoRecord,
  password: ZeroizingBytes,
) -> BoxFuture<'static, anyhow::Result<Outcome>> {
  Box::pin(async move {
    let local = sudo_exec::local_hostname()?;
    let (program, args) =
      sudo_exec::invocation(&record.host, &local, &record.command, record.timeout_sec);
    sudo_exec::run(&program, &args, password, record.timeout_sec).await
  })
}

/// The executor task: it runs the command to completion whether or not the approving client is still connected, then
/// records the outcome and wakes the session. A failure to write the outcome is logged, and the record stays `running`
/// until the next restart marks it interrupted.
async fn execute(
  features: Arc<FeatureContext>,
  dispatch: Arc<Dispatcher>,
  home: PathBuf,
  record: SudoRecord,
  password: ZeroizingBytes,
  run: RunFn,
) {
  let id = record.id.clone();
  let (status, exit_code, summary) = match run(record, password).await {
    Ok(outcome) => {
      let status = if outcome.exit_code == Some(0) { Status::Done } else { Status::Failed };
      (status, outcome.exit_code, outcome.output_summary)
    }
    Err(error) => (Status::Failed, None, format!("{error:#}")),
  };
  if let Err(error) = finish(&features, &dispatch, &home, &id, status, exit_code, summary).await {
    tracing::error!(request = %id, error = format!("{error:#}"), "sudo_request_finish_failed");
  }
}

async fn finish(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  home: &Path,
  id: &str,
  status: Status,
  exit_code: Option<i32>,
  summary: String,
) -> anyhow::Result<()> {
  let _guard = lock::acquire(id).await;
  let mut record =
    store::read(home, id)?.ok_or_else(|| anyhow::anyhow!("request {id} vanished while it ran"))?;
  record.status = status;
  record.exit_code = exit_code;
  record.output_summary = Some(summary);
  record.finished_at = Some(rfc3339(timestamps::utc_now()));
  store::write(home, &record)?;
  notify_logged(features, dispatch, &record, None).await;
  Ok(())
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RejectBody {
  #[serde(default)]
  reason: Option<String>,
}

/// `POST /api/host-auth/sudo-requests/{id}/reject`: the operator declines a pending request. The command does not run.
async fn reject(
  State(state): State<SudoApiState>,
  RoutePath(id): RoutePath<String>,
  headers: HeaderMap,
  body: Bytes,
) -> Response {
  let features = &state.features;
  let caller = match resolve_caller(&headers, features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  if !caller.is_operator() {
    return refused(
      StatusCode::FORBIDDEN,
      "rejecting a sudo request requires operator credentials",
    );
  }
  let body: RejectBody = if body.is_empty() {
    RejectBody::default()
  } else {
    match serde_json::from_slice(&body) {
      Ok(body) => body,
      Err(error) => {
        return refused(StatusCode::BAD_REQUEST, &format!("the request body is invalid: {error}"));
      }
    }
  };
  if !is_valid_id(&id) {
    return refused(StatusCode::NOT_FOUND, "no such sudo request");
  }
  let home = match home() {
    Ok(home) => home,
    Err(error) => return failure(error),
  };
  match reject_locked(features, &state.dispatch, &home, &id, body.reason.as_deref()).await {
    Ok(Ok(record)) => responses::json(StatusCode::OK, &json!(record)),
    Ok(Err(response)) => response,
    Err(error) => failure(error),
  }
}

async fn reject_locked(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  home: &Path,
  id: &str,
  reason: Option<&str>,
) -> anyhow::Result<Result<SudoRecord, Response>> {
  let _guard = lock::acquire(id).await;
  let Some(mut record) = store::read(home, id)? else {
    return Ok(Err(refused(StatusCode::NOT_FOUND, "no such sudo request")));
  };
  if record.status != Status::Pending {
    return Ok(Err(refused(
      StatusCode::CONFLICT,
      &format!("request {id} is {}", status_word(record.status)),
    )));
  }
  let now = timestamps::utc_now();
  if is_due(&record, now)? {
    expire_locked(features, dispatch, home, &mut record, now).await;
    return Ok(Err(refused(StatusCode::CONFLICT, &format!("request {id} is expired"))));
  }
  record.status = Status::Rejected;
  record.decided_at = Some(rfc3339(now));
  record.finished_at = Some(rfc3339(now));
  store::write(home, &record)?;
  notify_logged(features, dispatch, &record, reason).await;
  Ok(Ok(record))
}

/// Ends a pending request whose TTL has run out. The caller holds the request's lock and has checked the record.
async fn expire_locked(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  home: &Path,
  record: &mut SudoRecord,
  now: OffsetDateTime,
) {
  record.status = Status::Expired;
  record.finished_at = Some(rfc3339(now));
  match store::write(home, record) {
    Ok(()) => notify_logged(features, dispatch, record, None).await,
    Err(error) => {
      tracing::error!(request = %record.id, error = format!("{error:#}"), "sudo_request_expire_failed")
    }
  }
}

/// Expires every pending request whose TTL has run out. Each one is re-read under its lock, so a request that another
/// path already ended is skipped and its session is never woken twice.
pub async fn expire_due(features: &FeatureContext, dispatch: &Dispatcher) -> anyhow::Result<()> {
  expire_due_in(features, dispatch, &home()?).await
}

/// `expire_due` over the request directory of `home`.
async fn expire_due_in(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  home: &Path,
) -> anyhow::Result<()> {
  let now = timestamps::utc_now();
  for candidate in store::list(home)? {
    if candidate.status != Status::Pending || !is_due(&candidate, now)? {
      continue;
    }
    let _guard = lock::acquire(&candidate.id).await;
    let Some(mut record) = store::read(home, &candidate.id)? else {
      continue;
    };
    if record.status == Status::Pending && is_due(&record, now)? {
      expire_locked(features, dispatch, home, &mut record, now).await;
    }
  }
  Ok(())
}

/// At service start: a request that was `running` when the server stopped did not finish, so it is marked `interrupted`
/// and never retried.
pub async fn recover_interrupted(
  features: &FeatureContext,
  dispatch: &Dispatcher,
) -> anyhow::Result<()> {
  recover_interrupted_in(features, dispatch, &home()?).await
}

/// `recover_interrupted` over the request directory of `home`.
async fn recover_interrupted_in(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  home: &Path,
) -> anyhow::Result<()> {
  for candidate in store::list(home)? {
    if candidate.status != Status::Running {
      continue;
    }
    let _guard = lock::acquire(&candidate.id).await;
    let Some(mut record) = store::read(home, &candidate.id)? else {
      continue;
    };
    if record.status != Status::Running {
      continue;
    }
    record.status = Status::Interrupted;
    record.finished_at = Some(rfc3339(timestamps::utc_now()));
    store::write(home, &record)?;
    notify_logged(features, dispatch, &record, None).await;
  }
  Ok(())
}

/// The session message of one ended request, persisted and broadcast, then the session woken with it. `note` replaces
/// the default detail, which the record's status and outcome give.
async fn notify(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  record: &SudoRecord,
  note: Option<&str>,
) -> anyhow::Result<()> {
  let detail = match note {
    Some(note) => note.to_string(),
    None => default_detail(record),
  };
  let content = format!(
    "Sudo request {} on {} is {}: {detail}",
    record.id,
    record.host,
    status_word(record.status)
  );
  let event = json!({
    "type": event_types::AGENT_MESSAGE,
    "content": content,
    ACTOR_FIELD: ACTOR_SYSTEM,
    event_types::FROM_SESSION_NAME: SENDER,
  });
  features.store.persist_and_broadcast(&record.session_id, event).await?;
  dispatch.dispatch_pending(&record.session_id).await?;
  Ok(())
}

fn default_detail(record: &SudoRecord) -> String {
  match record.status {
    Status::Done | Status::Failed => {
      let code = record.exit_code.map_or_else(|| "none".to_string(), |code| code.to_string());
      format!("exit code {code}.\n{}", record.output_summary.as_deref().unwrap_or_default())
    }
    Status::Rejected => "rejected by the operator; the command did not run".to_string(),
    Status::Expired => {
      format!("no decision within {SUDO_REQUEST_TTL_SEC} seconds; the command did not run")
    }
    Status::Interrupted => {
      "the server restarted while the command ran; it is not retried".to_string()
    }
    Status::Pending | Status::Running => "still awaiting a decision or running".to_string(),
  }
}

/// Notifies the session of an ended request. A failure is logged, not raised: the record is already written, so the
/// request's outcome stands and the session is simply not woken.
async fn notify_logged(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  record: &SudoRecord,
  note: Option<&str>,
) {
  if let Err(error) = notify(features, dispatch, record, note).await {
    tracing::error!(request = %record.id, error = format!("{error:#}"), "sudo_request_notify_failed");
  }
}

/// Whether the request `id` holds the operator's decision now, which the login wait reads.
pub fn is_pending(id: &str) -> anyhow::Result<bool> {
  if !is_valid_id(id) {
    return Ok(false);
  }
  let Some(record) = store::read(&home()?, id)? else {
    return Ok(false);
  };
  is_open(&record, timestamps::utc_now())
}

/// The count the `/home` card badge shows: the browser-login rows that need the user, read from the cached state, plus
/// the requests that hold the operator's decision. It runs no live probe.
pub fn home_pending_count(features: &FeatureContext) -> anyhow::Result<usize> {
  let now = timestamps::utc_now();
  let mut open = 0;
  for record in store::list(&home()?)? {
    if is_open(&record, now)? {
      open += 1;
    }
  }
  let cfg = features.config.get()?;
  let state = host_auth::load_state(&host_auth::default_state_path()?);
  let needs_user = rows::rows(&state, &browser_logins(&cfg), now)?
    .iter()
    .filter(|row| row["state"] == RowState::NeedsUser.id())
    .count();
  Ok(open + needs_user)
}

#[cfg(test)]
#[path = "sudo_api_tests.rs"]
mod tests;
