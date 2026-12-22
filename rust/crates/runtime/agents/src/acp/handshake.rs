//! The ACP handshake of one agent process: `initialize`, then the session, then the session's setup request. Each
//! request is written after the previous response has appeared in the raw log, so the session id is known before the
//! first prompt is written.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_services::midturn_delivery::ExitedProbe;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::acp::codec::{
  INITIALIZE_ID, SESSION_ID, SESSION_SETUP_ID, SharedSession, line_bytes, read_output_before,
};
use crate::acp::{
  is_unknown_model_error, model_catalog_unavailable_message, session_loaded_models,
};

/// How often the handshake reads the raw log for its response.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Which session the process takes: the one a turn resumes, or a new one.
pub enum SessionStart {
  Load(String),
  New,
}

/// The request the handshake writes after the session answers, when the session needs one set up.
pub enum SessionSetup {
  /// `session/set_model` with `modelId`, for an agent that selects its model per session.
  SetModel { model: String },
  /// `session/set_config_option` with `configId` and `value`, for an agent that exposes session options instead.
  SetConfigOption { config_id: String, value: Value },
}

impl SessionSetup {
  /// The request's method and params, once the session id is known.
  fn request(&self, session_id: &str) -> (&'static str, Value) {
    match self {
      Self::SetModel { model } => {
        ("session/set_model", json!({"sessionId": session_id, "modelId": model}))
      }
      Self::SetConfigOption { config_id, value } => (
        "session/set_config_option",
        json!({"sessionId": session_id, "configId": config_id, "value": value}),
      ),
    }
  }
}

/// The handshake's parameters: the session, the working directory the session runs in, and the setup the session
/// takes once it exists.
pub struct HandshakeSpec {
  pub start: SessionStart,
  pub cwd: PathBuf,
  pub setup: SessionSetup,
}

/// Runs the handshake on `stdin`, reading the responses from `raw_path`. The session id the agent answers with is set
/// into `session`. A refused request or a process that exits before its answer ends the run with an error. That exit
/// closes the prompt's pipe, so its error is a broken pipe and `transport::unread_prompt` judges it by the exit code.
pub async fn run(
  stdin: &mut (dyn AsyncWrite + Send + Unpin),
  raw_path: &Path,
  exited: &ExitedProbe,
  session: &SharedSession,
  spec: &HandshakeSpec,
) -> anyhow::Result<()> {
  let initialize = json!({
    "protocolVersion": 1,
    "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
  });
  write_request(stdin, INITIALIZE_ID, "initialize", initialize).await?;
  await_result(raw_path, exited, INITIALIZE_ID, None).await?;

  let cwd = spec.cwd.to_string_lossy().into_owned();
  let (method, params) = match &spec.start {
    SessionStart::Load(id) => {
      ("session/load", json!({"sessionId": id, "cwd": cwd, "mcpServers": []}))
    }
    SessionStart::New => ("session/new", json!({"cwd": cwd, "mcpServers": []})),
  };
  write_request(stdin, SESSION_ID, method, params).await?;
  let result = await_result(raw_path, exited, SESSION_ID, None).await?;
  let models_loaded = session_loaded_models(&result);
  let session_id = answered_session_id(method, &spec.start, &result)?;
  *session.lock().expect("ACP session mutex is not poisoned") = Some(session_id.clone());

  let (method, params) = spec.setup.request(&session_id);
  write_request(stdin, SESSION_SETUP_ID, method, params).await?;
  await_result(raw_path, exited, SESSION_SETUP_ID, Some(models_loaded)).await?;
  Ok(())
}

/// The session a session request's answer names. A `session/load` request names its session, and its answer need not
/// repeat the id: the live Devin CLI's load answer carries none, so the loaded id stands for the session. A
/// `session/new` answer must name the session it created.
fn answered_session_id(
  method: &str,
  start: &SessionStart,
  result: &Value,
) -> anyhow::Result<String> {
  if let Some(id) = result.get("sessionId").and_then(Value::as_str) {
    return Ok(id.to_string());
  }
  match start {
    SessionStart::Load(id) => Ok(id.clone()),
    SessionStart::New => bail!("ACP agent answered {method} without a sessionId"),
  }
}

async fn write_request(
  stdin: &mut (dyn AsyncWrite + Send + Unpin),
  id: u64,
  method: &str,
  params: Value,
) -> anyhow::Result<()> {
  let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
  stdin
    .write_all(&line_bytes(&request))
    .await
    .with_context(|| format!("writing {method} to ACP agent"))?;
  stdin.flush().await.with_context(|| format!("flushing {method} to ACP agent"))?;
  Ok(())
}

/// Waits until the raw log holds the response to request `id`, and returns its result.
async fn await_result(
  raw_path: &Path,
  exited: &ExitedProbe,
  id: u64,
  models_loaded: Option<bool>,
) -> anyhow::Result<Value> {
  loop {
    let response = read_output_before(raw_path, u64::MAX)?.into_iter().find(|line| {
      line.get("id").and_then(Value::as_u64) == Some(id) && line.get("method").is_none()
    });
    if let Some(response) = response {
      if let Some(error) = response.get("error") {
        if id == SESSION_SETUP_ID && models_loaded == Some(false) && is_unknown_model_error(error) {
          bail!("{}", model_catalog_unavailable_message(error));
        }
        bail!("ACP agent refused request {id}: {error}");
      }
      return response
        .get("result")
        .cloned()
        .with_context(|| format!("ACP agent answered request {id} without a result"));
    }
    if exited() {
      let message = format!("ACP agent exited before it answered request {id}");
      return Err(io::Error::new(ErrorKind::BrokenPipe, message).into());
    }
    tokio::time::sleep(POLL_INTERVAL).await;
  }
}

#[cfg(test)]
mod tests {
  use std::io::Write;
  use std::sync::{Arc, Mutex};

  use super::{HandshakeSpec, SessionSetup, SessionStart, run};
  use crate::temporary_unavailable::is_temporary_unavailable_error;
  use charliebot_services::midturn_delivery::ExitedProbe;
  use serde_json::{Value, json};
  use tokio::io::{AsyncBufReadExt, BufReader};

  async fn run_handshake(
    start: SessionStart,
    session_response: Value,
    model_response: Value,
  ) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let raw_path = temp.path().join("raw.log");
    std::fs::write(&raw_path, "")?;
    let (mut stdin, server) = tokio::io::duplex(4096);
    let server_raw_path = raw_path.clone();
    let server = tokio::spawn(async move {
      let mut reader = BufReader::new(server);
      loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
          return Ok::<(), anyhow::Error>(());
        }
        let request: Value = serde_json::from_str(&line)?;
        let id = request["id"].as_u64().expect("handshake requests carry ids");
        let mut response = match id {
          1 => json!({"result": {"protocolVersion": 1}}),
          2 => session_response.clone(),
          3 => model_response.clone(),
          _ => unreachable!("the handshake sends only three requests"),
        };
        response["jsonrpc"] = json!("2.0");
        response["id"] = json!(id);
        let mut raw = std::fs::OpenOptions::new().append(true).open(&server_raw_path)?;
        raw.write_all(format!("{response}\n").as_bytes())?;
        raw.flush()?;
      }
    });
    let exited: ExitedProbe = Arc::new(|| false);
    let session = Arc::new(Mutex::new(None));
    let spec = HandshakeSpec {
      start,
      cwd: temp.path().to_path_buf(),
      setup: SessionSetup::SetModel { model: "gemini-3.8-flash-low".to_string() },
    };
    let result = run(&mut stdin, &raw_path, &exited, &session, &spec).await;
    drop(stdin);
    server.await??;
    result
  }

  #[tokio::test]
  async fn a_process_that_exits_before_its_answer_is_a_broken_pipe() {
    let temp = tempfile::tempdir().unwrap();
    let raw_path = temp.path().join("raw.log");
    std::fs::write(&raw_path, "").unwrap();
    let (mut stdin, _server) = tokio::io::duplex(4096);
    let exited: ExitedProbe = Arc::new(|| true);
    let spec = HandshakeSpec {
      start: SessionStart::New,
      cwd: temp.path().to_path_buf(),
      setup: SessionSetup::SetModel { model: "gemini-3.8-flash-low".to_string() },
    };
    let session = Arc::new(Mutex::new(None));
    let error = run(&mut stdin, &raw_path, &exited, &session, &spec).await.unwrap_err();
    let io_error = error.downcast_ref::<std::io::Error>().expect("the error is an io error");
    assert_eq!(io_error.kind(), std::io::ErrorKind::BrokenPipe);
  }

  fn session_response(models: Option<Value>) -> Value {
    let mut result = json!({"sessionId": "session-1"});
    if let Some(models) = models {
      result["models"] = json!({"availableModels": models});
    }
    json!({"result": result})
  }

  #[tokio::test(start_paused = true)]
  async fn an_unknown_model_after_an_empty_catalog_is_temporary_unavailable() {
    for start in [SessionStart::New, SessionStart::Load("previous-session".to_string())] {
      let error = run_handshake(
        start,
        session_response(None),
        json!({"error": {"code": -32602, "message": "Unknown model ID: gemini-3.8-flash-low"}}),
      )
      .await
      .expect_err("an empty catalog cannot confirm the model id");
      assert!(is_temporary_unavailable_error(&error.to_string()), "{error:#}");
      assert!(error.to_string().contains("Unknown model ID: gemini-3.8-flash-low"));
    }
  }

  #[tokio::test(start_paused = true)]
  async fn an_unknown_model_with_a_loaded_catalog_keeps_the_request_refusal() {
    let error = run_handshake(
      SessionStart::New,
      session_response(Some(json!([{"modelId": "gemini-3.8-flash-low"}]))),
      json!({"error": {"code": -32602, "message": "Unknown model ID: gemini-3.8-flash-low"}}),
    )
    .await
    .expect_err("the loaded catalog confirms a genuine model refusal");
    assert!(error.to_string().contains("ACP agent refused request 3"), "{error:#}");
    assert!(!is_temporary_unavailable_error(&error.to_string()));
  }

  #[tokio::test(start_paused = true)]
  async fn an_empty_catalog_still_accepts_a_successful_model_selection() -> anyhow::Result<()> {
    run_handshake(SessionStart::New, session_response(None), json!({"result": {}})).await
  }

  #[tokio::test(start_paused = true)]
  async fn a_session_authentication_refusal_fails_fast() {
    for start in [SessionStart::New, SessionStart::Load("previous-session".to_string())] {
      let error = run_handshake(
        start,
        json!({"error": {"code": -32000, "message": "Authentication required"}}),
        json!({"result": {}}),
      )
      .await
      .expect_err("an authentication refusal ends the handshake");
      assert!(error.to_string().contains("ACP agent refused request 2"), "{error:#}");
      assert!(!is_temporary_unavailable_error(&error.to_string()));
    }
  }

  #[tokio::test(start_paused = true)]
  async fn a_load_answer_without_a_session_id_is_the_loaded_session() -> anyhow::Result<()> {
    run_handshake(
      SessionStart::Load("previous-session".to_string()),
      json!({"result": {"modes": {}}}),
      json!({"result": {}}),
    )
    .await
  }

  #[tokio::test(start_paused = true)]
  async fn a_new_session_answer_without_a_session_id_fails() {
    let error =
      run_handshake(SessionStart::New, json!({"result": {"modes": {}}}), json!({"result": {}}))
        .await
        .expect_err("a new session's answer must name the session");
    assert!(error.to_string().contains("answered session/new without a sessionId"), "{error:#}");
  }

  #[tokio::test(start_paused = true)]
  async fn a_config_option_setup_sends_set_config_option_with_its_value() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let raw_path = temp.path().join("raw.log");
    std::fs::write(&raw_path, "")?;
    let (mut stdin, server) = tokio::io::duplex(4096);
    let server_raw_path = raw_path.clone();
    let server = tokio::spawn(async move {
      let mut reader = BufReader::new(server);
      let mut setup: Option<Value> = None;
      loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
          return Ok::<Option<Value>, anyhow::Error>(setup);
        }
        let request: Value = serde_json::from_str(&line)?;
        let id = request["id"].as_u64().expect("handshake requests carry ids");
        if id == 3 {
          setup = Some(json!({
            "method": request["method"],
            "params": request["params"],
          }));
        }
        let mut result = match id {
          1 => json!({"result": {"protocolVersion": 1}}),
          2 => json!({"result": {"sessionId": "session-1"}}),
          3 => json!({"result": {"configOptions": []}}),
          _ => unreachable!("the handshake sends only three requests"),
        };
        result["jsonrpc"] = json!("2.0");
        result["id"] = json!(id);
        let mut raw = std::fs::OpenOptions::new().append(true).open(&server_raw_path)?;
        raw.write_all(format!("{result}\n").as_bytes())?;
        raw.flush()?;
      }
    });
    let exited: ExitedProbe = Arc::new(|| false);
    let session = Arc::new(Mutex::new(None));
    let spec = HandshakeSpec {
      start: SessionStart::New,
      cwd: temp.path().to_path_buf(),
      setup: SessionSetup::SetConfigOption {
        config_id: "mode".to_string(),
        value: json!("bypass"),
      },
    };
    run(&mut stdin, &raw_path, &exited, &session, &spec).await?;
    drop(stdin);
    let setup = server.await??.expect("the handshake wrote its setup request");
    assert_eq!(setup["method"], "session/set_config_option");
    assert_eq!(setup["params"]["configId"], "mode");
    assert_eq!(setup["params"]["value"], "bypass");
    assert_eq!(setup["params"]["sessionId"], "session-1");
    Ok(())
  }
}
