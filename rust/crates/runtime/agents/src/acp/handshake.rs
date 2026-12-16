//! The ACP handshake of one agent process: `initialize`, then the session, then the model. Each request is written after
//! the previous response has appeared in the raw log, so the session id is known before the first prompt is written.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_services::midturn_delivery::ExitedProbe;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::acp::codec::{
  INITIALIZE_ID, MODEL_ID, SESSION_ID, SharedSession, line_bytes, read_output_before,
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

/// The handshake's parameters: the session, the working directory the session runs in, and the model it selects.
pub struct HandshakeSpec {
  pub start: SessionStart,
  pub cwd: PathBuf,
  pub model: String,
}

/// Runs the handshake on `stdin`, reading the responses from `raw_path`. The session id the agent answers with is set
/// into `session`. A refused request or a process that exits before its answer ends the run with an error.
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
  let session_id = result
    .get("sessionId")
    .and_then(Value::as_str)
    .with_context(|| format!("ACP agent answered {method} without a sessionId"))?
    .to_string();
  *session.lock().expect("ACP session mutex is not poisoned") = Some(session_id.clone());

  let model = json!({"sessionId": session_id, "modelId": spec.model});
  write_request(stdin, MODEL_ID, "session/set_model", model).await?;
  await_result(raw_path, exited, MODEL_ID, Some(models_loaded)).await?;
  Ok(())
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
        if id == MODEL_ID && models_loaded == Some(false) && is_unknown_model_error(error) {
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
      bail!("ACP agent exited before it answered request {id}");
    }
    tokio::time::sleep(POLL_INTERVAL).await;
  }
}

#[cfg(test)]
mod tests {
  use std::io::Write;
  use std::sync::{Arc, Mutex};

  use super::{HandshakeSpec, SessionStart, run};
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
      model: "gemini-3.8-flash-low".to_string(),
    };
    let result = run(&mut stdin, &raw_path, &exited, &session, &spec).await;
    drop(stdin);
    server.await??;
    result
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
}
