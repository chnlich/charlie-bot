use std::collections::HashMap;
#[cfg(test)]
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use charliebot_core::logging::AGENTS_LOG_TARGET;
use reqwest::{Method, RequestBuilder};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

#[cfg(test)]
use super::TurnEvent;
use super::{ACTIVE_TURNS, OpenCodeServer, Turn, TurnOrigin};
use crate::drivers::opencode::{opencode_limits, protocol};

impl OpenCodeServer {
  /// The registration of a run whose event ownership belongs to its raw-log relay.
  pub(crate) fn register_relay_claimed(
    self: &Arc<Self>,
    session_id: &str,
    directory: &str,
    process_id: u32,
  ) -> anyhow::Result<Arc<Turn>> {
    self.register_inner(session_id, directory, process_id, TurnOrigin::RelayClaimed)
  }

  pub(super) fn register_adopted(
    self: &Arc<Self>,
    session_id: &str,
    directory: &str,
    process_id: u32,
    process_start: String,
  ) -> anyhow::Result<Arc<Turn>> {
    self.register_inner(session_id, directory, process_id, TurnOrigin::Adopted { process_start })
  }

  /// The registration of a control-stream turn for dispatch tests.
  #[cfg(test)]
  pub fn register(
    self: &Arc<Self>,
    session_id: &str,
    directory: &str,
    process_id: u32,
  ) -> anyhow::Result<Arc<Turn>> {
    self.register_inner(session_id, directory, process_id, TurnOrigin::Control)
  }

  pub(super) fn register_inner(
    self: &Arc<Self>,
    session_id: &str,
    directory: &str,
    process_id: u32,
    origin: TurnOrigin,
  ) -> anyhow::Result<Arc<Turn>> {
    let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
    if state.turns.contains_key(session_id) {
      bail!("opencode session {session_id} already has a running turn");
    }
    let turn = Arc::new(Turn {
      session_id: session_id.to_string(),
      directory: directory.to_string(),
      process_id,
      server: Arc::downgrade(self),
      origin,
      cleanup_shells: true,
      #[cfg(test)]
      events: Mutex::new(VecDeque::new()),
      #[cfg(test)]
      ready: Notify::new(),
      finished: AtomicBool::new(false),
    });
    state.turns.insert(session_id.to_string(), Arc::clone(&turn));
    if let Some(idle) = state.idle.take() {
      idle.abort();
    }
    ACTIVE_TURNS
      .get_or_init(|| Mutex::new(HashMap::new()))
      .lock()
      .expect("opencode active turn map is not poisoned")
      .insert(process_id, Arc::downgrade(&turn));
    Ok(turn)
  }

  pub(super) fn unregister(self: &Arc<Self>, turn: &Turn) {
    let (should_idle, stop_adopted) = {
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      if state.turns.get(&turn.session_id).is_some_and(|found| std::ptr::eq(found.as_ref(), turn)) {
        state.turns.remove(&turn.session_id);
      }
      let no_turns = state.turns.is_empty() && state.claims.is_empty();
      let should_idle = no_turns
        && state.claims.is_empty()
        && !state.stopping
        && state.process.as_ref().is_some_and(|process| process.alive())
        && !state.adopted;
      let stop_adopted = no_turns
        && !state.stopping
        && state.process.as_ref().is_some_and(|process| process.alive() && process.adopted);
      (should_idle, stop_adopted)
    };
    if should_idle {
      self.arm_idle();
    }
    if stop_adopted {
      let server = Arc::clone(self);
      self.track(tokio::spawn(async move {
        if let Err(error) = server.stop().await {
          tracing::error!(target: AGENTS_LOG_TARGET, error = %error, "opencode_adopted_server_stop_failed");
        }
      }));
    }
  }

  /// The interrupt of the named session, which waits for its event before a later turn sends a prompt.
  pub async fn interrupt(&self, session_id: &str) -> anyhow::Result<bool> {
    self.add_pending(session_id);
    let result = async {
      let response = self
        .client_request(Method::POST, &format!("/api/session/{session_id}/interrupt"))?
        .send()
        .await?;
      let response = response.error_for_status()?;
      let body = response.json::<Value>().await?;
      body
        .get("interrupted")
        .and_then(Value::as_bool)
        .context("opencode interrupt response has no boolean 'interrupted' field")
    }
    .await;
    let interrupted = match result {
      Ok(interrupted) => interrupted,
      Err(error) => {
        self.settle_one(session_id);
        return Err(error);
      }
    };
    if !interrupted {
      self.settle_one(session_id);
    }
    Ok(interrupted)
  }

  /// The wait for every earlier interrupt of this session to produce its event.
  pub async fn wait_interrupts_settled(&self, session_id: &str) -> anyhow::Result<()> {
    let notify = self.settled_notify(session_id);
    let wait = async {
      loop {
        let notified = notify.notified();
        if self.pending_count(session_id) == 0 {
          return;
        }
        notified.await;
      }
    };
    if tokio::time::timeout(self.timeouts()?.interrupt_settle, wait).await.is_err() {
      bail!(
        "earlier interrupt of opencode session {session_id} did not settle within {} s",
        self.timeouts()?.interrupt_settle.as_secs_f64()
      );
    }
    Ok(())
  }

  /// The removal of every shell for this session that belongs to this turn's directory.
  pub async fn delete_shells(&self, session_id: &str, directory: &str) -> anyhow::Result<()> {
    let response = self
      .client_request(Method::GET, "/api/shell")?
      .query(&[("location[directory]", directory)])
      .send()
      .await?;
    let body = response.error_for_status()?.json::<Value>().await?;
    let shells = body
      .get("data")
      .and_then(Value::as_array)
      .context("opencode shell list has no data array")?;
    for shell in shells {
      if shell.pointer("/metadata/sessionID").and_then(Value::as_str) != Some(session_id) {
        continue;
      }
      let id =
        shell.get("id").and_then(Value::as_str).context("opencode shell has no string id")?;
      self
        .client_request(Method::DELETE, &format!("/api/shell/{id}"))?
        .query(&[("location[directory]", directory)])
        .send()
        .await?
        .error_for_status()?;
    }
    Ok(())
  }

  pub(crate) fn client_request(
    &self,
    method: Method,
    path: &str,
  ) -> anyhow::Result<RequestBuilder> {
    let process = self.process()?;
    let (client, base_url) = process.client()?;
    Ok(
      client
        .request(method, format!("{base_url}{path}"))
        .timeout(opencode_limits::OPENCODE_HTTP_API_TIMEOUT)
        .basic_auth("opencode", Some(&process.password)),
    )
  }

  pub(super) fn dispatch(self: &Arc<Self>, event: Value) {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or_default();
    if event_type == protocol::SERVER_CONNECTED {
      let state = self.state.lock().expect("opencode server state mutex is not poisoned");
      if let Some(connected) = &state.connected_tx {
        let _ = connected.send(true);
      }
      return;
    }
    let session_id = event.pointer("/data/sessionID").and_then(Value::as_str).map(str::to_string);
    let Some(session_id) = session_id else {
      return;
    };
    if event_type == protocol::EXECUTION_INTERRUPTED {
      self.settle_one(&session_id);
    }
    let turn = self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .turns
      .get(&session_id)
      .cloned();
    if let Some(turn) = turn {
      if !turn.origin.relays_events() {
        #[cfg(test)]
        turn.push(TurnEvent::Event(event));
      }
    } else if event_type == protocol::EXECUTION_STARTED {
      tracing::warn!(target: AGENTS_LOG_TARGET, session_id, "opencode_unclaimed_execution_interrupted");
      let server = Arc::clone(self);
      self.track(tokio::spawn(async move {
        if let Err(error) = server.interrupt(&session_id).await {
          tracing::error!(target: AGENTS_LOG_TARGET, session_id, error = %error, "opencode_unclaimed_interrupt_failed");
        }
      }));
    }
  }

  pub(super) fn track(&self, task: JoinHandle<()>) {
    self.state.lock().expect("opencode server state mutex is not poisoned").tasks.push(task);
  }

  pub(super) fn add_pending(&self, session_id: &str) {
    *self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .pending
      .entry(session_id.to_string())
      .or_default() += 1;
  }

  pub(super) fn settle_one(&self, session_id: &str) {
    let notify = {
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      let count = state.pending.entry(session_id.to_string()).or_default();
      if *count > 0 {
        *count -= 1;
      }
      state.settled.get(session_id).cloned()
    };
    if let Some(notify) = notify {
      notify.notify_one();
    }
  }

  pub(super) fn pending_count(&self, session_id: &str) -> usize {
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .pending
      .get(session_id)
      .copied()
      .unwrap_or(0)
  }

  pub(super) fn settled_notify(&self, session_id: &str) -> Arc<Notify> {
    Arc::clone(
      self
        .state
        .lock()
        .expect("opencode server state mutex is not poisoned")
        .settled
        .entry(session_id.to_string())
        .or_insert_with(|| Arc::new(Notify::new())),
    )
  }
}
