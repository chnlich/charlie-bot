//! Live user-message delivery for manager turns and worker work runs, the runtime half that every backend shares.
//!
//! A backend that takes live input supplies a `MidturnCodec`, which owns its wire format: it encodes one stdin write
//! per message and reads the agent's output into three neutral signals (inputs delivered, turn ended, usage). This
//! module owns everything around the codec: the serialized stdin writes, the de-duplication of input ids, the request
//! ledger (a write-ahead input log written before each write), the `input_delivered` events, and the turn end that
//! closes the input. It names no backend, model, option or CLI, and no wire field.
//!
//! The backend that has no codec keeps today's behavior: its pending input waits for the next turn.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::SystemTime;

use anyhow::{Context, bail};
use charliebot_core::event_types;
use charliebot_core::fsutil;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskType};
use charliebot_store::run_records::{MIDTURN_INPUT_LOG_NAME, RunKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::watch::{self, Receiver, Sender};

mod delivery_event;
mod input_write;
mod owed_initial;
mod system_input;

/// The writes a restarted codec found the agent never received, in send order.
pub struct OwedInitial {
  /// The encoded `session/set_model` or `session/set_config_option` line, or `None` when the setup was answered.
  pub setup: Option<Vec<u8>>,
  /// The framed initial prompt, written as the session's first `session/prompt`.
  pub prompt: String,
}

/// The `backend_kwargs` key that turns the live user-input path on for one Run. The backend's
/// `midturn_launch_kwargs` writes it, and the task dispatcher reads it before binding the process, so both match this
/// name instead of spelling it.
pub const BACKEND_KWARG: &str = "midturn_delivery";

/// The `backend_kwargs` key that names the Run whose live input the launched process takes. The backend's
/// `midturn_launch_kwargs` writes it, and the backend reads it to bind its delivery state to that Run, so both match
/// this name instead of spelling it.
pub const RUN_ID_KWARG: &str = "midturn_run_id";

/// The `backend_kwargs` key that marks a Run on its own session: no other pool member can take its input, so its
/// rate-limit waits take the longer bounds. The task dispatcher writes it and the backend reads it, so both match this
/// name instead of spelling it.
pub const RATE_LIMIT_WAITS_ALONE_KWARG: &str = "rate_limit_waits_alone";

/// Whether the spawned child has exited, read by the mid-turn delivery path before it writes.
pub type ExitedProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// One write to the agent's input: the request key that names it in the input log, and the bytes to write.
pub struct EncodedInput {
  pub key: String,
  pub line: Vec<u8>,
}

/// An initial prompt encoded and logged in the input log, awaiting its write. `previous_len` is the log's length
/// before the line, which a failed write rolls back to.
pub struct StagedPrompt {
  key: String,
  previous_len: u64,
  line: Vec<u8>,
}

impl StagedPrompt {
  /// The bytes to write to the live stdin.
  pub fn line(&self) -> &[u8] {
    &self.line
  }
}

/// A neutral signal of a codec's reading of the agent's output.
#[derive(Debug, PartialEq, Eq)]
pub enum MidturnSignal {
  /// The agent has received the requests named by these keys, each counted once.
  Delivered(Vec<String>),
  /// The agent's turn has ended, with the status the codec gives it. The runtime closes the input under the write lock,
  /// and only while no written request still awaits its answer.
  TurnEnded { succeeded: bool },
}

/// What a codec makes of one raw output event: the events it translates to, and its neutral signals.
pub struct Observed {
  pub events: Vec<Value>,
  pub signals: Vec<MidturnSignal>,
}

/// One backend's mid-turn wire format. The runtime calls it under its own locks; a codec does no I/O of its own.
pub trait MidturnCodec: Send {
  /// The Run's initial prompt as one stdin write.
  fn encode_prompt(&mut self, prompt: &str) -> anyhow::Result<EncodedInput>;

  /// One pending user input, as one stdin write. The key names the write in the input log.
  /// `None` when the codec takes no more input in this turn: the input waits for the next turn.
  fn encode_input(&mut self, input_id: &str, content: &str)
  -> anyhow::Result<Option<EncodedInput>>;

  /// The next write the codec itself owes the agent, such as a prompt that continues a failed one. It carries no user
  /// input. A codec that owes none keeps the default.
  fn take_system_input(&mut self) -> anyhow::Result<Option<EncodedInput>> {
    Ok(None)
  }

  /// The writes a restart found the agent never received, in send order, or `None` when the turn's first prompt was
  /// written or the codec cannot prove it was not. A codec that resumes from its output's answers keeps the default.
  fn take_owed_initial(&mut self) -> Option<OwedInitial> {
    None
  }

  /// The end of the wait that holds the next system input back. `take_system_input` gives nothing, and no user input
  /// is written, until `end_system_input_wait`.
  fn system_input_wait(&self) -> Option<SystemTime> {
    None
  }

  /// Ends the wait, so the held system input is due.
  fn end_system_input_wait(&mut self) {}

  /// Names a system write that the input log holds, before `resume` reads the output again.
  fn restore_system_input(&mut self, _key: &str) -> anyhow::Result<()> {
    Ok(())
  }

  /// Removes a write from codec state when logging or writing it failed, so later output cannot acknowledge it.
  fn write_failed(&mut self, key: &str);

  /// One raw output event, read in order.
  fn observe(&mut self, raw: &Value) -> anyhow::Result<Observed>;

  /// The events of agent text that the codec read and still holds, which it then no longer holds. A codec that emits
  /// each piece of text as it reads it keeps the default.
  fn take_open_text(&mut self) -> Vec<Value> {
    Vec::new()
  }

  /// Whether the turn may end now: no written request still awaits its answer.
  fn turn_may_end(&self) -> bool;

  /// Rebuilds the codec's state after a restart. `logged_keys` names every write the input log holds, and the codec
  /// reads its own output up to `cursor` (the follower's checkpoint) to learn which of them were answered. The replay
  /// takes no delivery: `restore_undelivered` names the writes that still await one.
  fn resume(
    &mut self,
    logged_keys: &[String],
    transport_dir: &Path,
    cursor: u64,
  ) -> anyhow::Result<()>;

  /// Sets the writes that still await their delivery, after the output before the cursor is replayed. `undelivered`
  /// names the logged writes whose inputs the session chat does not record as delivered. A codec that reads delivery
  /// from the output itself keeps no such set and ignores it.
  fn restore_undelivered(&mut self, undelivered: &[String]) -> anyhow::Result<()>;
}

/// One input-log record: a write's key, and the input event ids it carries (none for the initial prompt and for a
/// system write).
#[derive(Serialize, Deserialize)]
struct LedgerLine {
  key: String,
  inputs: Vec<String>,
}

/// The stdin writer and the exit probe of one process of a Run.
struct Writer {
  stdin: Option<Box<dyn AsyncWrite + Send + Unpin>>,
  exited: Option<ExitedProbe>,
  closed: bool,
  write_error: Option<String>,
}

/// The request ledger of one Run: each written key with its input ids, and every input id already attempted.
#[derive(Default)]
struct Ledger {
  inputs_by_key: HashMap<String, Vec<String>>,
  attempted_inputs: HashSet<String>,
}

/// The turn-end bookkeeping: a candidate end the codec signaled, and whether the turn has ended.
#[derive(Default)]
struct Turn {
  candidate: Option<bool>,
  status: Option<bool>,
}

/// The delivery state of one Run's process: the codec, the writer, the ledger and the turn end.
pub struct DeliveryState {
  run_id: String,
  writer: tokio::sync::Mutex<Writer>,
  codec: Mutex<Box<dyn MidturnCodec>>,
  ledger: Mutex<Ledger>,
  input_log: OnceLock<PathBuf>,
  turn: Mutex<Turn>,
  initial_written: (Sender<bool>, Receiver<bool>),
  released: AtomicBool,
  /// The inputs offered during a system input's wait, written after it.
  held: Mutex<Vec<(String, String)>>,
  /// Whether a timer runs for the current wait.
  wait_timed: AtomicBool,
  /// This state, for the timer that ends a wait.
  this: Weak<DeliveryState>,
}

impl DeliveryState {
  /// The state of one process of `run_id`, with its codec. The initial prompt is not yet written.
  pub fn new(run_id: &str, codec: Box<dyn MidturnCodec>) -> Arc<Self> {
    Arc::new_cyclic(|this| Self {
      held: Mutex::default(),
      wait_timed: AtomicBool::new(false),
      this: this.clone(),
      run_id: run_id.to_string(),
      writer: tokio::sync::Mutex::new(Writer {
        stdin: None,
        exited: None,
        closed: false,
        write_error: None,
      }),
      codec: Mutex::new(codec),
      ledger: Mutex::new(Ledger::default()),
      input_log: OnceLock::new(),
      turn: Mutex::new(Turn::default()),
      initial_written: watch::channel(false),
      released: AtomicBool::new(false),
    })
  }

  /// The Run directory that holds the input log. Every write names it, so it is set before the first write.
  pub fn set_run_dir(&self, run_dir: &Path) -> anyhow::Result<()> {
    let path = run_dir.join(MIDTURN_INPUT_LOG_NAME);
    let existing = self.input_log.get_or_init(|| path.clone());
    if *existing != path {
      bail!(
        "Run {} names two input logs: {} and {}",
        self.run_id,
        existing.display(),
        path.display()
      );
    }
    Ok(())
  }

  /// Loads the ledger from the input log and lets the codec rebuild its state from its output. A Run with no input log
  /// yet has an empty ledger.
  pub fn resume(&self, transport_dir: &Path, cursor: u64) -> anyhow::Result<()> {
    let logged = self.read_input_log()?;
    let keys = logged.iter().map(|line| line.key.clone()).collect::<Vec<_>>();
    self.restore_system_inputs(&logged)?;
    {
      let mut ledger = self.ledger.lock().expect("mid-turn ledger mutex is not poisoned");
      for line in logged {
        ledger.attempted_inputs.extend(line.inputs.iter().cloned());
        ledger.inputs_by_key.insert(line.key, line.inputs);
      }
    }
    self.codec.lock().expect("mid-turn codec mutex is not poisoned").resume(
      &keys,
      transport_dir,
      cursor,
    )
  }

  /// Restores which logged writes still await their delivery, once the output before the cursor has been replayed. The
  /// session chat's `input_delivered` facts decide it: a replayed answer cannot tell a write logged before the restart
  /// from one logged after the answer it would otherwise claim.
  pub fn restore_delivered(&self, delivered: &HashSet<String>) -> anyhow::Result<()> {
    let undelivered = {
      let ledger = self.ledger.lock().expect("mid-turn ledger mutex is not poisoned");
      ledger
        .inputs_by_key
        .iter()
        .filter(|(_, inputs)| inputs.iter().any(|input| !delivered.contains(input)))
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>()
    };
    self
      .codec
      .lock()
      .expect("mid-turn codec mutex is not poisoned")
      .restore_undelivered(&undelivered)
  }

  fn read_input_log(&self) -> anyhow::Result<Vec<LedgerLine>> {
    let Some(path) = self.input_log.get() else {
      return Ok(Vec::new());
    };
    let text = match std::fs::read_to_string(path) {
      Ok(text) => text,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
      Err(error) => {
        return Err(error).with_context(|| format!("reading the input log {}", path.display()));
      }
    };
    text
      .lines()
      .map(|line| {
        serde_json::from_str::<LedgerLine>(line).with_context(|| {
          format!("the input log {} holds a line that is not a ledger record", path.display())
        })
      })
      .collect()
  }

  /// Appends one write to the input log before the write itself, returning the old file length for a failed write.
  fn log_write(&self, key: &str, inputs: Vec<String>) -> anyhow::Result<u64> {
    let path =
      self.input_log.get().with_context(|| format!("Run {} has no input log", self.run_id))?;
    let before = match std::fs::metadata(path) {
      Ok(metadata) => metadata.len(),
      Err(error) if error.kind() == ErrorKind::NotFound => 0,
      Err(error) => {
        return Err(error).with_context(|| format!("reading the input log {}", path.display()));
      }
    };
    let mut line =
      serde_json::to_string(&LedgerLine { key: key.to_string(), inputs: inputs.clone() })?;
    line.push('\n');
    // 0o666 is the mode `OpenOptions` creates a file with by default, so the umask still decides the file's access bits.
    fsutil::append_line(path, line.as_bytes(), 0o666)
      .with_context(|| format!("appending to the input log {}", path.display()))?;
    let mut ledger = self.ledger.lock().expect("mid-turn ledger mutex is not poisoned");
    ledger.inputs_by_key.insert(key.to_string(), inputs);
    Ok(before)
  }

  /// Removes a failed write's last input-log line. The caller holds the writer lock, so no later line can follow it.
  fn rollback_write(&self, key: &str, previous_len: u64) -> anyhow::Result<()> {
    let path =
      self.input_log.get().with_context(|| format!("Run {} has no input log", self.run_id))?;
    let rollback = (|| -> anyhow::Result<()> {
      let file = OpenOptions::new().write(true).open(path)?;
      file.set_len(previous_len)?;
      file.sync_all()?;
      Ok(())
    })();
    self.ledger.lock().expect("mid-turn ledger mutex is not poisoned").inputs_by_key.remove(key);
    rollback
      .with_context(|| format!("removing failed write {key} from the input log {}", path.display()))
  }

  fn write_failed(&self, key: &str) {
    self.codec.lock().expect("mid-turn codec mutex is not poisoned").write_failed(key);
  }

  async fn wait_initial_written(&self) {
    let mut receiver = self.initial_written.1.clone();
    while !*receiver.borrow() {
      if receiver.changed().await.is_err() {
        return;
      }
    }
  }

  /// Reattaches a reopened live input (such as a named pipe) after a server restart.
  pub async fn reattach_stdin(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
  ) -> anyhow::Result<()> {
    let mut writer = self.writer.lock().await;
    if self.released.load(Ordering::Acquire) || writer.closed {
      return Ok(());
    }
    writer.exited = Some(exited);
    writer.stdin = Some(stdin);
    self.initial_written.0.send_replace(true);
    self.write_owed_initial(&mut writer).await?;
    self.write_system_inputs(&mut writer).await
  }

  /// Writes the Run's initial prompt with its stdin left open. `exited` reports the child's exit.
  pub async fn write_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    prompt: &str,
  ) -> anyhow::Result<()> {
    let mut writer = self.writer.lock().await;
    if *self.initial_written.1.borrow() {
      bail!("Run {} already wrote its initial prompt", self.run_id);
    }
    writer.exited = Some(exited);
    writer.stdin = Some(stdin);
    let result = self.write_prompt_line(&mut writer, prompt).await;
    if let Err(error) = &result {
      writer.write_error = Some(error.to_string());
    }
    self.initial_written.0.send_replace(true);
    result
  }

  async fn write_prompt_line(&self, writer: &mut Writer, prompt: &str) -> anyhow::Result<()> {
    let staged = self.stage_prompt(prompt)?;
    match send(writer, staged.line()).await {
      Ok(()) => Ok(()),
      Err(error) => Err(self.fail_staged(&staged, error)),
    }
  }

  /// Encodes the initial prompt and logs its input-log line, before its write. A crash after the write then leaves a
  /// record of it.
  pub fn stage_prompt(&self, prompt: &str) -> anyhow::Result<StagedPrompt> {
    let encoded =
      self.codec.lock().expect("mid-turn codec mutex is not poisoned").encode_prompt(prompt)?;
    match self.log_write(&encoded.key, Vec::new()) {
      Ok(previous_len) => Ok(StagedPrompt { key: encoded.key, previous_len, line: encoded.line }),
      Err(error) => {
        self.write_failed(&encoded.key);
        Err(error)
      }
    }
  }

  /// Gives up a staged prompt whose write never started, because its thread could not start. The error is the
  /// thread's start error, with the rollback's failure added when the rollback fails too.
  pub fn abandon_prompt(&self, staged: StagedPrompt, error: io::Error) -> io::Error {
    io::Error::other(self.fail_staged(&staged, error.into()))
  }

  /// Records a staged prompt's write, made by a thread the spawn started, and opens the run to mid-turn input. `stdin`
  /// is the writer that the thread handed back with its stdin left open.
  pub async fn commit_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    staged: StagedPrompt,
    written: io::Result<()>,
  ) -> anyhow::Result<()> {
    let mut writer = self.writer.lock().await;
    if *self.initial_written.1.borrow() {
      bail!("Run {} already wrote its initial prompt", self.run_id);
    }
    writer.exited = Some(exited);
    writer.stdin = Some(stdin);
    let result = match written {
      Ok(()) => Ok(()),
      Err(error) => Err(self.fail_staged(&staged, error.into())),
    };
    if let Err(error) = &result {
      writer.write_error = Some(error.to_string());
    }
    self.initial_written.0.send_replace(true);
    result?;
    // The agent can reject the prompt before this commit, while no stdin is held for the system write it owes.
    self.write_system_inputs(&mut writer).await
  }

  /// Settles a staged prompt whose write failed: its input-log line is rolled back and its record marked failed.
  fn fail_staged(&self, staged: &StagedPrompt, error: anyhow::Error) -> anyhow::Error {
    let rollback = self.rollback_write(&staged.key, staged.previous_len);
    self.write_failed(&staged.key);
    match rollback {
      Ok(()) => error,
      Err(rollback_error) => anyhow::anyhow!(
        "writing initial prompt failed: {error:#}; rolling back its input-log record failed: {rollback_error:#}"
      ),
    }
  }

  /// Each composed input written once to the live stdin, returning the input ids this call wrote.
  ///
  /// `inputs` carries one composed `(input id, content)` pair per pending user event. An id is logged once per Run: a
  /// later offer of the same id writes nothing.
  pub async fn offer(&self, inputs: Vec<(String, String)>) -> anyhow::Result<Vec<String>> {
    self.wait_initial_written().await;
    let mut writer = self.writer.lock().await;
    if let Some(error) = &writer.write_error {
      return Err(anyhow::anyhow!(error.clone()));
    }
    let mut written = Vec::new();
    if self.released.load(Ordering::Acquire) || writer.closed {
      return Ok(written);
    }
    if writer.stdin.is_none() || writer.exited.as_ref().is_some_and(|exited| exited()) {
      return Ok(written);
    }
    self.write_inputs(&mut writer, inputs, &mut written).await?;
    Ok(written)
  }

  /// Reads one raw output event through the codec. Each delivered request becomes an `input_delivered` event for each
  /// input id it carries, and a turn end is kept as a candidate until `settle_turn` applies it.
  pub fn observe(&self, raw: &Value) -> anyhow::Result<Vec<Value>> {
    let observed = self.codec.lock().expect("mid-turn codec mutex is not poisoned").observe(raw)?;
    let mut events = observed.events;
    for signal in observed.signals {
      match signal {
        MidturnSignal::Delivered(keys) => {
          let ledger = self.ledger.lock().expect("mid-turn ledger mutex is not poisoned");
          for key in keys {
            let input_ids = ledger.inputs_by_key.get(&key).into_iter().flatten();
            for input_id in input_ids {
              events.push(json!({
                "type": event_types::INPUT_DELIVERED,
                (event_types::INPUT_EVENT_ID): input_id,
                (event_types::RUN_ID): self.run_id,
              }));
            }
          }
        }
        MidturnSignal::TurnEnded { succeeded } => {
          self.turn.lock().expect("mid-turn turn mutex is not poisoned").candidate =
            Some(succeeded);
        }
      }
    }
    Ok(events)
  }

  /// The events of the agent text the codec still holds. A follower takes them once it reads no more output of a turn
  /// that it will not hand to another follower. A follower that lets its process go leaves them: the next one reads the
  /// same output again.
  pub fn take_open_text(&self) -> Vec<Value> {
    self.codec.lock().expect("mid-turn codec mutex is not poisoned").take_open_text()
  }

  /// Writes the codec's owed system inputs, then applies a candidate turn end under the write lock. The input closes only when no written request still awaits its
  /// answer; otherwise the candidate lapses, and the answer that clears the last request signals it again.
  ///
  /// When a resumed or drained Run holds no open stdin handle, settling still records the closed state and status so
  /// post-restart follows and scans observe the turn end.
  pub async fn settle_turn(&self) -> anyhow::Result<()> {
    self.write_system_inputs(&mut *self.writer.lock().await).await?;
    let Some(succeeded) =
      self.turn.lock().expect("mid-turn turn mutex is not poisoned").candidate.take()
    else {
      return Ok(());
    };
    if self.writer.lock().await.stdin.is_some() {
      self.wait_initial_written().await;
    }
    let mut writer = self.writer.lock().await;
    if writer.closed || self.released.load(Ordering::Acquire) {
      return Ok(());
    }
    if !self.codec.lock().expect("mid-turn codec mutex is not poisoned").turn_may_end() {
      return Ok(());
    }
    writer.closed = true;
    writer.stdin = None;
    self.turn.lock().expect("mid-turn turn mutex is not poisoned").status = Some(succeeded);
    Ok(())
  }

  /// The status the codec gave the turn's end, once the runtime closed the input for it: `Some(true)` for a turn that
  /// succeeded, `None` while the turn has not ended.
  pub fn turn_status(&self) -> Option<bool> {
    self.turn.lock().expect("mid-turn turn mutex is not poisoned").status
  }

  /// Marks the Run's state released once its terminal fact is recorded.
  fn release(&self) {
    self.released.store(true, Ordering::Release);
    self.initial_written.0.send_replace(true);
  }
}

async fn send(writer: &mut Writer, line: &[u8]) -> anyhow::Result<()> {
  let stdin = writer.stdin.as_mut().context("the mid-turn stdin writer is missing")?;
  stdin.write_all(line).await?;
  stdin.flush().await?;
  Ok(())
}

/// The process states of the Runs this server runs, keyed by Run id, with the count of processes each Run has bound.
#[derive(Default)]
struct RunEntry {
  state: Option<Arc<DeliveryState>>,
  processes: usize,
}

fn runs() -> &'static Mutex<HashMap<String, RunEntry>> {
  static RUNS: OnceLock<Mutex<HashMap<String, RunEntry>>> = OnceLock::new();
  RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn state_of(run_id: &str) -> Option<Arc<DeliveryState>> {
  runs()
    .lock()
    .expect("mid-turn delivery registry is not poisoned")
    .get(run_id)
    .and_then(|entry| entry.state.clone())
}

/// How many processes this server has bound to `run_id`. A relayed process reads it to number itself.
pub fn bound_processes(run_id: &str) -> usize {
  runs()
    .lock()
    .expect("mid-turn delivery registry is not poisoned")
    .get(run_id)
    .map_or(0, |entry| entry.processes)
}

/// Registers `state` as the delivery state of its Run's live process, so the dispatcher can offer inputs to it.
pub fn bind_process(state: Arc<DeliveryState>) {
  let mut registry = runs().lock().expect("mid-turn delivery registry is not poisoned");
  let entry = registry.entry(state.run_id.clone()).or_default();
  entry.state = Some(state);
  entry.processes += 1;
}

/// Whether a manager session takes live user input. Its turn is a manager turn of a manager profile.
pub fn is_manager_session(meta: &SessionMetadata) -> bool {
  meta.profile == TaskProfile::Manager
}

/// Whether a Run of `run_kind` in `meta`'s session takes live user input: a manager turn of a manager session, or a
/// work run of a worker session that is not a cold read and runs on this machine. Review, iteration and scheduled runs
/// keep the plain-text stdin path, and a cold read ignores message text, so its messages wait for the next run. A work
/// run on an improve host keeps the plain-text stdin path too: the remote launcher copies its whole stdin before it
/// starts the round, so a stdin that the server holds open would never reach the end of the copy.
pub fn is_gated_run(meta: &SessionMetadata, run_kind: RunKind) -> bool {
  match run_kind {
    RunKind::ManagerTurn => is_manager_session(meta),
    RunKind::Work => {
      meta.profile == TaskProfile::Worker
        && !meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::ColdRead))
        && meta.improve_host().is_none()
    }
    RunKind::Review | RunKind::Iteration | RunKind::ScheduledStep | RunKind::ConditionsCheck => {
      false
    }
  }
}

/// The Run id that enables the live input path, or `None` for the plain-text stdin path.
///
/// `Err` when a gated Run carries no Run id: the initial prompt and every offer name it.
pub fn launch_kwargs(
  meta: &SessionMetadata,
  run_kind: RunKind,
  run_id: Option<&str>,
) -> anyhow::Result<Option<String>> {
  if !is_gated_run(meta, run_kind) {
    return Ok(None);
  }
  match run_id.filter(|value| !value.is_empty()) {
    Some(run_id) => Ok(Some(run_id.to_string())),
    None => bail!("a gated {} Run needs its Run id", run_kind.as_str()),
  }
}

/// Offers `inputs` to the live process of `run_id`, returning the input ids it wrote (`DeliveryState::offer`).
pub async fn offer(run_id: &str, inputs: Vec<(String, String)>) -> anyhow::Result<Vec<String>> {
  let Some(state) = state_of(run_id) else {
    return Ok(Vec::new());
  };
  state.offer(inputs).await
}

/// Releases the Run's process state once its terminal fact is recorded.
pub fn release_run(run_id: &str) {
  let Some(entry) =
    runs().lock().expect("mid-turn delivery registry is not poisoned").remove(run_id)
  else {
    return;
  };
  if let Some(state) = entry.state {
    state.release();
  }
}

/// Reads the input log of a Run directory: the keys of every write it logged.
pub fn logged_keys(run_dir: &Path) -> anyhow::Result<Vec<String>> {
  let path = run_dir.join(MIDTURN_INPUT_LOG_NAME);
  match std::fs::read_to_string(&path) {
    Ok(text) => text
      .lines()
      .map(|line| {
        serde_json::from_str::<LedgerLine>(line).map(|record| record.key).with_context(|| {
          format!("the input log {} holds a line that is not a ledger record", path.display())
        })
      })
      .collect(),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error).with_context(|| format!("reading the input log {}", path.display())),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::pin::Pin;
  use std::task::Poll;
  mod failed_write_race;

  /// A codec that encodes each write as one line, names it by its input id, and signals delivery and turn end from
  /// the raw events it reads: a `delivered` event delivers the key it names, an `answer` event delivers every write
  /// still awaiting one, and a `result` event ends the turn.
  struct TestCodec {
    unanswered: HashSet<String>,
    undelivered: Vec<String>,
  }

  impl MidturnCodec for TestCodec {
    fn encode_prompt(&mut self, prompt: &str) -> anyhow::Result<EncodedInput> {
      self.unanswered.insert("run".to_string());
      Ok(EncodedInput { key: "run".to_string(), line: format!("{prompt}\n").into_bytes() })
    }

    fn encode_input(
      &mut self,
      input_id: &str,
      content: &str,
    ) -> anyhow::Result<Option<EncodedInput>> {
      self.unanswered.insert(input_id.to_string());
      self.undelivered.push(input_id.to_string());
      Ok(Some(EncodedInput {
        key: input_id.to_string(),
        line: format!("{content}\n").into_bytes(),
      }))
    }

    fn write_failed(&mut self, key: &str) {
      self.unanswered.remove(key);
      self.undelivered.retain(|input_id| input_id != key);
    }

    fn observe(&mut self, raw: &Value) -> anyhow::Result<Observed> {
      let mut signals = Vec::new();
      if let Some(key) = raw.get("delivered").and_then(Value::as_str) {
        self.unanswered.remove(key);
        signals.push(MidturnSignal::Delivered(vec![key.to_string()]));
      }
      if raw.get("answer").is_some() && !self.undelivered.is_empty() {
        signals.push(MidturnSignal::Delivered(std::mem::take(&mut self.undelivered)));
      }
      if raw.get("type").and_then(Value::as_str) == Some("result") {
        self.unanswered.remove("run");
        signals.push(MidturnSignal::TurnEnded { succeeded: true });
      }
      Ok(Observed { events: vec![raw.clone()], signals })
    }

    fn turn_may_end(&self) -> bool {
      self.unanswered.is_empty()
    }

    fn resume(
      &mut self,
      logged_keys: &[String],
      _transport_dir: &Path,
      _cursor: u64,
    ) -> anyhow::Result<()> {
      self.unanswered.extend(logged_keys.iter().cloned());
      Ok(())
    }

    fn restore_undelivered(&mut self, undelivered: &[String]) -> anyhow::Result<()> {
      self.undelivered = undelivered.to_vec();
      Ok(())
    }
  }

  #[derive(Clone, Default)]
  struct Recording(Arc<Mutex<Vec<u8>>>);

  impl AsyncWrite for Recording {
    fn poll_write(
      self: Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
      buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
      self.0.lock().expect("recording mutex is not poisoned").extend_from_slice(buf);
      Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
      self: Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
      Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
      self: Pin<&mut Self>,
      _cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
      Poll::Ready(Ok(()))
    }
  }

  fn codec() -> Box<dyn MidturnCodec> {
    Box::new(TestCodec { unanswered: HashSet::new(), undelivered: Vec::new() })
  }

  fn lines(recording: &Recording) -> Vec<String> {
    String::from_utf8(recording.0.lock().unwrap().clone())
      .unwrap()
      .lines()
      .map(str::to_string)
      .collect()
  }

  #[tokio::test]
  async fn each_input_is_logged_before_its_write_and_written_once() {
    let dir = tempfile::tempdir().unwrap();
    let run_id = "run-offer-once";
    let state = DeliveryState::new(run_id, codec());
    state.set_run_dir(dir.path()).unwrap();
    let recording = Recording::default();
    state.write_prompt(Box::new(recording.clone()), Arc::new(|| false), "prompt").await.unwrap();
    bind_process(Arc::clone(&state));

    assert_eq!(offer(run_id, vec![("m1".into(), "first".into())]).await.unwrap(), ["m1"]);
    assert_eq!(
      offer(run_id, vec![("m1".into(), "first".into())]).await.unwrap(),
      Vec::<String>::new()
    );
    assert_eq!(lines(&recording), ["prompt", "first"]);
    assert_eq!(logged_keys(dir.path()).unwrap(), ["run", "m1"]);
    release_run(run_id);
  }

  #[tokio::test]
  async fn a_failed_input_write_stays_queued_and_does_not_hold_the_turn_open() {
    use std::io;

    #[derive(Clone, Default)]
    struct FailAfterPrompt(Arc<Mutex<usize>>);

    impl AsyncWrite for FailAfterPrompt {
      fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
      ) -> Poll<io::Result<usize>> {
        let mut writes = self.0.lock().expect("write counter mutex is not poisoned");
        if *writes > 0 {
          return Poll::Ready(Err(io::Error::new(ErrorKind::BrokenPipe, "closed input")));
        }
        *writes += 1;
        Poll::Ready(Ok(buf.len()))
      }

      fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
      ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
      }

      fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
      ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
      }
    }

    let dir = tempfile::tempdir().unwrap();
    let run_id = "run-failed-write";
    let state = DeliveryState::new(run_id, codec());
    state.set_run_dir(dir.path()).unwrap();
    state
      .write_prompt(Box::new(FailAfterPrompt::default()), Arc::new(|| false), "prompt")
      .await
      .unwrap();
    bind_process(Arc::clone(&state));

    assert!(offer(run_id, vec![("m1".into(), "lost write".into())]).await.is_err());
    assert_eq!(
      offer(run_id, vec![("m1".into(), "lost write".into())]).await.unwrap(),
      Vec::<String>::new()
    );
    assert_eq!(
      logged_keys(dir.path()).unwrap(),
      ["run"],
      "the failed write is removed from restart state"
    );

    let answer = state.observe(&json!({"answer": true})).unwrap();
    assert!(!answer.iter().any(|event| event["type"] == event_types::INPUT_DELIVERED));
    state.observe(&json!({"type": "result"})).unwrap();
    state.settle_turn().await.unwrap();
    assert_eq!(state.turn_status(), Some(true), "the failed request no longer holds the turn open");
    release_run(run_id);
  }

  #[tokio::test]
  async fn a_delivered_request_becomes_one_input_delivered_event_and_a_turn_end_waits_for_answers()
  {
    let dir = tempfile::tempdir().unwrap();
    let run_id = "run-settle";
    let state = DeliveryState::new(run_id, codec());
    state.set_run_dir(dir.path()).unwrap();
    state.write_prompt(Box::new(Recording::default()), Arc::new(|| false), "prompt").await.unwrap();
    bind_process(Arc::clone(&state));
    offer(run_id, vec![("m2".into(), "second".into())]).await.unwrap();

    // The turn-end candidate of the prompt's answer lapses while `m2` awaits its answer.
    state.observe(&json!({"type": "result"})).unwrap();
    state.settle_turn().await.unwrap();
    assert!(state.turn_status().is_none());

    let events = state.observe(&json!({"delivered": "m2"})).unwrap();
    assert_eq!(events[1]["type"], event_types::INPUT_DELIVERED);
    assert_eq!(events[1][event_types::INPUT_EVENT_ID], "m2");
    assert_eq!(events[1]["run_id"], run_id);
    assert!(state.delivery_event_is_committed(&events[1]).await.unwrap());
    assert_eq!(
      state.observe(&json!({"delivered": "m2"})).unwrap().len(),
      2,
      "the codec's own delivery repeats"
    );

    state.observe(&json!({"type": "result"})).unwrap();
    state.settle_turn().await.unwrap();
    assert_eq!(state.turn_status(), Some(true));
    assert_eq!(
      offer(run_id, vec![("m3".into(), "late".into())]).await.unwrap(),
      Vec::<String>::new()
    );
    release_run(run_id);
  }

  #[tokio::test]
  async fn a_restarted_state_rebuilds_its_ledger_from_the_input_log() {
    let dir = tempfile::tempdir().unwrap();
    let run_id = "run-resume";
    let first = DeliveryState::new(run_id, codec());
    first.set_run_dir(dir.path()).unwrap();
    first.write_prompt(Box::new(Recording::default()), Arc::new(|| false), "prompt").await.unwrap();
    bind_process(Arc::clone(&first));
    offer(run_id, vec![("m4".into(), "kept".into())]).await.unwrap();
    release_run(run_id);

    let restarted = DeliveryState::new(run_id, codec());
    restarted.set_run_dir(dir.path()).unwrap();
    restarted.resume(dir.path(), 0).unwrap();
    let recording = Recording::default();
    restarted.writer.lock().await.stdin = Some(Box::new(recording.clone()));
    restarted.writer.lock().await.exited = Some(Arc::new(|| false));
    restarted.initial_written.0.send_replace(true);
    assert_eq!(
      restarted.offer(vec![("m4".into(), "kept".into())]).await.unwrap(),
      Vec::<String>::new()
    );
    assert_eq!(restarted.offer(vec![("m5".into(), "new".into())]).await.unwrap(), ["m5"]);
    assert_eq!(lines(&recording), ["new"], "the logged input is not written again");
    assert_eq!(logged_keys(dir.path()).unwrap(), ["run", "m4", "m5"]);
  }

  #[tokio::test]
  async fn a_restart_delivers_only_the_writes_the_chat_does_not_record_as_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let run_id = "run-restore";
    let first = DeliveryState::new(run_id, codec());
    first.set_run_dir(dir.path()).unwrap();
    first.write_prompt(Box::new(Recording::default()), Arc::new(|| false), "prompt").await.unwrap();
    bind_process(Arc::clone(&first));
    offer(run_id, vec![("m4".into(), "delivered".into()), ("m5".into(), "pending".into())])
      .await
      .unwrap();
    release_run(run_id);

    let restarted = DeliveryState::new(run_id, codec());
    restarted.set_run_dir(dir.path()).unwrap();
    restarted.resume(dir.path(), 0).unwrap();
    restarted.restore_delivered(&HashSet::from(["m4".to_string()])).unwrap();
    let events = restarted.observe(&json!({ "answer": true })).unwrap();
    let delivered = events
      .iter()
      .filter(|event| event["type"] == event_types::INPUT_DELIVERED)
      .map(|event| event[event_types::INPUT_EVENT_ID].as_str().unwrap())
      .collect::<Vec<_>>();
    assert_eq!(delivered, ["m5"], "the chat's delivered write is not claimed again");
  }

  #[tokio::test]
  async fn an_input_log_line_that_is_not_a_ledger_record_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(MIDTURN_INPUT_LOG_NAME), "not json\n").unwrap();
    let state = DeliveryState::new("run-broken-log", codec());
    state.set_run_dir(dir.path()).unwrap();
    assert!(state.resume(dir.path(), 0).is_err());
  }

  #[test]
  fn live_input_goes_to_manager_turns_and_worker_work_runs_only() {
    use charliebot_store::metadata::TaskSpec;

    let manager = SessionMetadata::new("manager", "Manager", TaskProfile::Manager);
    let worker = SessionMetadata::new("worker", "Worker", TaskProfile::Worker);
    let mut cold_read = SessionMetadata::new("cold", "Cold read", TaskProfile::Worker);
    cold_read.task = Some(TaskSpec { task_type: Some(TaskType::ColdRead), ..TaskSpec::default() });
    let mut improve_round = SessionMetadata::new("round", "Improve round", TaskProfile::Worker);
    improve_round.task =
      Some(TaskSpec { improve_host: Some("improve.example".to_string()), ..TaskSpec::default() });
    let cases = [
      (&manager, RunKind::ManagerTurn, true),
      (&manager, RunKind::Work, false),
      (&worker, RunKind::ManagerTurn, false),
      (&worker, RunKind::Work, true),
      (&cold_read, RunKind::Work, false),
      (&improve_round, RunKind::Work, false),
      (&worker, RunKind::Review, false),
      (&worker, RunKind::Iteration, false),
      (&worker, RunKind::ScheduledStep, false),
    ];
    for (meta, run_kind, gated) in cases {
      assert_eq!(is_gated_run(meta, run_kind), gated, "{} {}", meta.id, run_kind.as_str());
    }
  }

  #[test]
  fn a_gated_run_without_its_run_id_is_an_error() {
    let worker = SessionMetadata::new("worker", "Worker", TaskProfile::Worker);
    assert_eq!(
      launch_kwargs(&worker, RunKind::Work, Some("run-1")).unwrap().as_deref(),
      Some("run-1")
    );
    assert!(launch_kwargs(&worker, RunKind::Work, None).is_err());
    assert_eq!(launch_kwargs(&worker, RunKind::Review, None).unwrap(), None);
  }
}
