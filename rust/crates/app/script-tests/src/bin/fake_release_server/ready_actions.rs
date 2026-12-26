//! The stand-in's routes of the switch's five ready actions: the voice upload and the page's voice menu, the
//! scheduled task's and the wake trigger's requests, and each check session's runs and bootstrap. Their behavior
//! fields and fired state live in `shared`'s `Behavior` and `State` through the structs there, so behavior.json
//! keeps its flat shape.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::net::TcpStream;

use charliebot_cli_common::route;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::config::sessions_dir_in;
use charliebot_core::event_types;
use charliebot_core::paging;
use charliebot_cron::TASKS_PATH as CRON_TASKS_PATH;
use charliebot_session_api::api as session_routes;
use charliebot_store::layout;
use charliebot_store::projection::{EVENT_COUNT_FIELD, PENDING_DRAFT_FIELD};
use charliebot_store::run_records::event_line;
use charliebot_store::trigger_files::FIRE_AT_FIELD;
use charliebot_triggers::triggers as trigger_routes;
use charliebot_voice::UPLOAD_PATH as VOICE_UPLOAD_PATH;
use http::StatusCode;
use serde_json::{Value, json};

use crate::shared::{ActionState, PARENT_SESSION, PROBE_SESSION, Server};

/// The check sessions of the switch's five ready actions.
const VOICE_SESSION: &str = "voice-session";
const CHAT_SESSION: &str = "chat-session";
const CRON_SESSION: &str = "cron-session";
const WAKE_SESSION: &str = "wake-session";

/// The session a `POST /api/sessions/` create names: the delegation check's, one of the ready actions', or the
/// probe's.
pub(crate) fn created_session(name: Option<&str>) -> &'static str {
  match name {
    Some("switch delegation") => PARENT_SESSION,
    Some("switch voice") => VOICE_SESSION,
    Some("switch chat") => CHAT_SESSION,
    Some("switch cron") => CRON_SESSION,
    Some("switch wake") => WAKE_SESSION,
    _ => PROBE_SESSION,
  }
}

/// The session id of an `/api/sessions/<id>/...` path when it names one of the ready actions' sessions.
fn session_of(path: &str) -> Option<&str> {
  let rest = path.strip_prefix(session_routes::SESSIONS_PATH)?;
  let session = rest.split('/').next()?;
  matches!(session, VOICE_SESSION | CHAT_SESSION | CRON_SESSION | WAKE_SESSION).then_some(session)
}

/// The request body as JSON. An empty body and a non-JSON content type, as the voice upload's multipart form
/// sends, parse as an empty object: the real routes read their own fields.
pub(crate) fn request_json(headers: &HashMap<String, String>, body: &[u8]) -> io::Result<Value> {
  if body.is_empty() {
    return Ok(json!({}));
  }
  if headers.get("content-type").is_some_and(|value| value.contains(APPLICATION_JSON)) {
    return serde_json::from_slice(body).map_err(io::Error::other);
  }
  Ok(json!({}))
}

impl ActionState {
  /// Drops the runs of a session that was just created again.
  pub(crate) fn forget_runs(&mut self, session: &str) {
    if session == CRON_SESSION {
      self.cron_fires = 0;
    }
    if session == WAKE_SESSION {
      self.wake_fires = 0;
    }
  }
}

impl Server {
  /// The routes of the switch's five ready actions. `None` leaves the request to the routes after them.
  pub(crate) fn action_route(
    &self,
    method: &str,
    path: &str,
    request: &Value,
  ) -> io::Result<Option<(u16, Value)>> {
    if method == "POST" && path == route::fill(VOICE_UPLOAD_PATH, &[VOICE_SESSION]) {
      return Ok(Some((200, json!({"text": "synthetic transcript"}))));
    }
    if method == "GET" && path.starts_with("/api/voice/recordings") {
      return Ok(Some((200, json!({"recordings": []}))));
    }
    if method == "POST" && path == CRON_TASKS_PATH {
      let name = request["name"].as_str().unwrap_or_default().to_string();
      // The create's cron and timezone fields, one JSON object per line beside calls.log, so a test can hold them to
      // the instance's zone and the check's wall time.
      let mut tasks =
        fs::OpenOptions::new().create(true).append(true).open(self.dir.join("cron_tasks.log"))?;
      writeln!(
        tasks,
        "{}",
        json!({"name": name, "cron": request["cron"], "timezone": request["timezone"]})
      )?;
      let fires = self.behavior.actions.cron_fire != "refused";
      {
        let mut state = self.lock();
        state.action_state.cron_name = name.clone();
        let repeat = state.action_state.cron_fires > 0 && self.behavior.later_input != "answers";
        state.action_state.cron_fires += u64::from(fires && !repeat);
      }
      if !fires {
        self.write_chat_error(
          CRON_SESSION,
          &format!(
            "scheduled task '{name}' did not run: the bound session's backend cannot take it"
          ),
        )?;
      }
      return Ok(Some((200, request.clone())));
    }
    if method == "DELETE"
      && path.strip_prefix(CRON_TASKS_PATH).is_some_and(|rest| rest.starts_with('/'))
    {
      return Ok(Some((200, json!({"ok": true}))));
    }
    if method == "POST" && path == trigger_routes::SCHEDULE_TRIGGER_PATH {
      let message = request["message"].as_str().unwrap_or_default().to_string();
      // The registration's message, one JSON string per line beside calls.log, so a test can hold what the woken
      // model reads.
      let mut triggers =
        fs::OpenOptions::new().create(true).append(true).open(self.dir.join("triggers.log"))?;
      writeln!(triggers, "{}", json!(message))?;
      let fires = self.behavior.actions.wake_fire != "never";
      {
        let mut state = self.lock();
        state.action_state.wake_message = message;
        let repeat = state.action_state.wake_fires > 0 && self.behavior.later_input != "answers";
        state.action_state.wake_fires += u64::from(fires && !repeat);
      }
      return Ok(Some((
        200,
        json!({"trigger_id": "trigger-1", (FIRE_AT_FIELD): "2026-01-01T00:00:00Z"}),
      )));
    }
    if method == "POST" && path.starts_with("/api/internal/triggers/") && path.ends_with("/cancel")
    {
      return Ok(Some((200, json!({"ok": true}))));
    }
    let Some(session) = session_of(path) else { return Ok(None) };
    if method == "GET" && path.contains("/runs") {
      return Ok(Some((200, self.action_runs(session))));
    }
    if method == "GET" && path.ends_with("/bootstrap") {
      return Ok(Some((200, self.action_bootstrap(session))));
    }
    if method == "POST" && path.ends_with("/archive") {
      return Ok(Some((200, json!({"archived": [session]}))));
    }
    if method == "POST" && path.contains("/runs/") && path.ends_with("/cancel") {
      return Ok(Some((200, json!({"ok": true}))));
    }
    Ok(None)
  }

  /// The runs listing of a ready action's session, when `path` names one.
  pub(crate) fn action_runs_answer(&self, path: &str) -> Option<(u16, Value)> {
    let session = session_of(path)?;
    Some((200, self.action_runs(session)))
  }

  /// One ready action's session runs: the newest run its scheduled tasks or triggers started, and none before one
  /// fired. The first run is `cron-run` or `wake-run`, the Nth ends in `-N`.
  fn action_runs(&self, session: &str) -> Value {
    let (cron, wake) = {
      let state = self.lock();
      (state.action_state.cron_fires, state.action_state.wake_fires)
    };
    let (name, fires) = match session {
      CRON_SESSION => ("cron-run", cron),
      WAKE_SESSION => ("wake-run", wake),
      _ => ("", 0),
    };
    let run = match fires {
      0 => None,
      1 => Some(name.to_string()),
      fires => Some(format!("{name}-{fires}")),
    };
    let hangs = session == WAKE_SESSION && self.behavior.actions.wake_fire == "hangs";
    let state = if hangs { "running" } else { "success" };
    let items: Vec<Value> = run.map(|id| json!({"id": id, "state": state})).into_iter().collect();
    json!({"items": items, (paging::NEXT_CURSOR): null})
  }

  /// One ready action's bootstrap: the task's or the trigger's input and the assistant's answer.
  fn action_bootstrap(&self, session: &str) -> Value {
    let (cron_name, wake_message) = {
      let state = self.lock();
      (state.action_state.cron_name.clone(), state.action_state.wake_message.clone())
    };
    let input = match session {
      CRON_SESSION => format!("This is the switch's scheduled-task check {cron_name}."),
      WAKE_SESSION => format!("[Scheduled trigger fired] {wake_message}"),
      _ => "switch check".to_string(),
    };
    json!({
      "messages": [
        {"role": "user", "content": input},
        {"role": "assistant", "content": "HELLO"},
      ],
      (PENDING_DRAFT_FIELD): Value::Null,
      (EVENT_COUNT_FIELD): 2,
      (session_routes::OLDEST_MESSAGE_ORDINAL_FIELD): 0,
      (session_routes::HAS_MORE_FIELD): false,
    })
  }

  /// Writes one assistant_error chat event, as the dispatch layer or a refused fire does.
  fn write_chat_error(&self, session: &str, text: &str) -> io::Result<()> {
    let dir = layout::data_dir(&sessions_dir_in(&self.home).join(session));
    fs::create_dir_all(&dir)?;
    fs::write(
      layout::chat_events_path(&sessions_dir_in(&self.home).join(session)),
      event_line(&json!({"type": event_types::ASSISTANT_ERROR, "content": text})),
    )
  }

  /// Answers GET / with the page's voice menu and logs the call, as the real index serves it.
  pub(crate) fn serve_index(&self, stream: &mut TcpStream) -> io::Result<()> {
    self.log_call("GET", "/")?;
    write_html(stream, 200, &self.voice_page())
  }

  /// The page's voice menu: the backend the behavior offers, or an empty list.
  fn voice_page(&self) -> String {
    let backend = &self.behavior.actions.voice_backend;
    let entries = if backend.is_empty() {
      String::new()
    } else {
      format!(
        "      {{id: \"{backend}\", label: \"Synthetic\", livePartials: false, unavailableReason: null}},\n"
      )
    };
    let default = if backend.is_empty() { "null".to_string() } else { format!("\"{backend}\"") };
    format!(
      "<html><script>\n    const VOICE_BACKENDS = [\n{entries}    ];\n    const VOICE_DEFAULT_BACKEND = {default};\n  </script></html>"
    )
  }
}

fn write_html(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
  let reason =
    StatusCode::from_u16(status).map_err(io::Error::other)?.canonical_reason().unwrap_or("Unknown");
  write!(
    stream,
    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
    body.len()
  )?;
  stream.write_all(body.as_bytes())
}
