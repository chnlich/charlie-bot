//! The one connection to the extension, and what the user did last in each site.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, timeout};

use crate::command::Command;

/// How long a command waits for the extension to connect, which looks every 30 seconds.
const CONNECT: Duration = Duration::from_secs(75);
/// How long the extension has to answer one command.
const ANSWER: Duration = Duration::from_secs(60);
/// How long one `wait` request is held before the CLI asks again.
const POLL: Duration = Duration::from_secs(10);
/// How long after the user's last act a wait ends.
const QUIET: Duration = Duration::from_secs(6);
/// How long a wait without a step tries to find one.
const AWAY: Duration = Duration::from_secs(10 * 60);
/// How long an open tab keeps the connection after the last command.
const NO_AGENT: Duration = Duration::from_secs(30 * 60);

/// The answer of one command.
#[derive(Debug, PartialEq)]
pub(crate) enum Answer {
  /// The extension's own answer.
  Done(Value),
  /// `LOOK`, `OFFLINE`, `CLOSED` or `STOPPED`.
  Word(&'static str),
  /// A wait that goes on.
  Pending,
  Error(String),
}

/// The sites with an open tab, each with the id of its step for the user, when it has one.
pub(crate) type Sites = HashMap<String, Option<String>>;

struct Link {
  id: u64,
  send: UnboundedSender<String>,
}

struct State {
  link: Option<Link>,
  links: u64,
  commands: u64,
  answers: HashMap<u64, oneshot::Sender<Value>>,
  /// As the extension last stated them.
  sites: Sites,
  /// The step of each site that the user last acted in, and when.
  used: HashMap<String, (String, Instant)>,
  /// The user stopped the extension, and it has not connected since.
  stopped: bool,
  busy: usize,
  last: Instant,
  linked: Instant,
}

pub(crate) struct Hub {
  state: Mutex<State>,
  changed: watch::Sender<()>,
}

/// One running command, which keeps the connection wanted until it is dropped.
struct Busy<'a>(&'a Hub);

impl Drop for Busy<'_> {
  fn drop(&mut self) {
    let mut state = self.0.lock();
    state.busy -= 1;
    state.last = Instant::now();
  }
}

impl Hub {
  pub(crate) fn new() -> Self {
    let now = Instant::now();
    Self {
      state: Mutex::new(State {
        link: None,
        links: 0,
        commands: 0,
        answers: HashMap::new(),
        sites: HashMap::new(),
        used: HashMap::new(),
        stopped: false,
        busy: 0,
        last: now,
        linked: now,
      }),
      changed: watch::Sender::new(()),
    }
  }

  fn lock(&self) -> MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  fn notify(&self) {
    self.changed.send_replace(());
  }

  /// Take a new connection that states `sites`, when a command is running or a recent one left a tab open. It replaces
  /// an older connection. `None` refuses it for now. Either way the extension runs, so a stop is over.
  pub(crate) fn attach(&self, sites: Sites) -> Option<(u64, UnboundedReceiver<String>)> {
    let (send, receive) = mpsc::unbounded_channel();
    let mut state = self.lock();
    state.stopped = false;
    if state.busy == 0 && (sites.is_empty() || state.last.elapsed() >= NO_AGENT) {
      return None;
    }
    state.links += 1;
    let id = state.links;
    state.link = Some(Link { id, send });
    state.sites = sites;
    drop(state);
    self.notify();
    Some((id, receive))
  }

  /// Note that the user stopped the extension. Every command answers `STOPPED` until it connects again.
  pub(crate) fn stop(&self) {
    self.lock().stopped = true;
    self.notify();
  }

  /// Whether the connection `id` is to be closed: nothing wants it, or a newer one replaced it.
  pub(crate) fn finished(&self, id: u64) -> bool {
    let state = self.lock();
    state.link.as_ref().is_none_or(|link| link.id != id)
      || state.busy == 0
        && (state.sites.is_empty() || state.last.elapsed() >= NO_AGENT || state.stopped)
  }

  pub(crate) fn detach(&self, id: u64) {
    let mut state = self.lock();
    if state.link.as_ref().is_some_and(|link| link.id == id) {
      state.link = None;
      state.linked = Instant::now();
    }
    drop(state);
    self.notify();
  }

  /// Note one message of the connection `id`. A replaced connection is not heard.
  pub(crate) fn take(&self, id: u64, data: Value) {
    let mut state = self.lock();
    if state.link.as_ref().is_none_or(|link| link.id != id) {
      return;
    }
    let text = |name: &str| data.get(name).and_then(Value::as_str).map(str::to_string);
    let site = text("site").unwrap_or_default();
    match data.get("event").and_then(Value::as_str) {
      Some("site") => {
        state.sites.insert(site, text("step"));
      }
      Some("used") => {
        if let Some(step) = text("step") {
          state.used.insert(site, (step, Instant::now()));
        }
      }
      Some("closed") => {
        state.sites.remove(&site);
      }
      Some("stopped") => state.stopped = true,
      _ => {
        let number = data.get("id").and_then(Value::as_u64);
        if let Some(answer) = number.and_then(|number| state.answers.remove(&number)) {
          let _ = answer.send(data);
        }
      }
    }
    drop(state);
    self.notify();
  }

  /// Carry out one command other than `wait`. `ask` only shows the step: the CLI then sends `wait` until a word ends it.
  pub(crate) async fn run(&self, command: Command) -> Answer {
    let _busy = self.busy();
    self.lock().used.remove(&command.site);
    self.send(command).await
  }

  fn busy(&self) -> Busy<'_> {
    self.lock().busy += 1;
    Busy(self)
  }

  /// Returns when the extension is connected or stopped, or after `CONNECT`.
  async fn connected(&self) -> bool {
    let mut changed = self.changed.subscribe();
    timeout(CONNECT, async {
      loop {
        {
          let state = self.lock();
          if state.link.is_some() || state.stopped {
            return;
          }
        }
        let _ = changed.changed().await;
      }
    })
    .await
    .is_ok()
  }

  async fn send(&self, command: Command) -> Answer {
    let mut changed = self.changed.subscribe();
    if !self.connected().await {
      return Answer::Word("OFFLINE");
    }
    let (number, link, mut answer) = {
      let mut state = self.lock();
      if state.stopped {
        return Answer::Word("STOPPED");
      }
      let Some((link, send)) = state.link.as_ref().map(|link| (link.id, link.send.clone())) else {
        return Answer::Word("OFFLINE");
      };
      state.commands += 1;
      let number = state.commands;
      let (tell, answer) = oneshot::channel();
      state.answers.insert(number, tell);
      let mut message = serde_json::to_value(&command).expect("a command is a JSON object");
      message["id"] = json!(number);
      if send.send(message.to_string()).is_err() {
        state.answers.remove(&number);
        return Answer::Word("OFFLINE");
      }
      (number, link, answer)
    };
    let answered = timeout(ANSWER, async {
      loop {
        {
          let state = self.lock();
          if state.stopped {
            return Err("STOPPED");
          }
          if state.link.as_ref().is_none_or(|current| current.id != link) {
            return Err("OFFLINE");
          }
        }
        tokio::select! {
          biased;
          value = &mut answer => return value.map_err(|_| "OFFLINE"),
          _ = changed.changed() => {}
        }
      }
    })
    .await;
    let mut state = self.lock();
    state.answers.remove(&number);
    let value = match answered {
      Err(_) => return Answer::Error("the extension gave no answer".to_string()),
      Ok(Err(word)) => return Answer::Word(word),
      Ok(Ok(value)) => value,
    };
    if let Some(error) = value.get("error").and_then(Value::as_str) {
      return Answer::Error(error.to_string());
    }
    Answer::Done(value)
  }

  /// Wait a few seconds for the word that ends the step `step` of `site`. Without a step, the site's open one is
  /// taken, once the extension has stated it. Returns the step that was waited for.
  pub(crate) async fn wait(&self, site: &str, step: Option<String>) -> (Answer, Option<String>) {
    let _busy = self.busy();
    let step = match step {
      Some(step) => step,
      None => match self.open_step(site).await {
        Ok(step) => step,
        Err(answer) => return (answer, None),
      },
    };
    let answer = self.word_of(site, &step).await;
    (answer, Some(step))
  }

  async fn open_step(&self, site: &str) -> Result<String, Answer> {
    self.connected().await;
    let state = self.lock();
    if state.stopped {
      return Err(Answer::Word("STOPPED"));
    }
    if state.link.is_none() {
      let away = state.linked.elapsed() >= AWAY;
      return Err(if away { Answer::Word("OFFLINE") } else { Answer::Pending });
    }
    match state.sites.get(site) {
      None => Err(Answer::Word("CLOSED")),
      Some(None) => Err(Answer::Error("no step is open for this site: use ask".to_string())),
      Some(Some(step)) => Ok(step.clone()),
    }
  }

  async fn word_of(&self, site: &str, step: &str) -> Answer {
    let mut changed = self.changed.subscribe();
    let until = Instant::now() + POLL;
    loop {
      {
        let mut state = self.lock();
        if state.stopped {
          return Answer::Word("STOPPED");
        }
        // A step that is no longer the site's one has ended: its tabs are gone, or a later `ask` replaced it.
        if state.link.is_some()
          && state.sites.get(site).is_none_or(|current| current.as_deref() != Some(step))
        {
          return Answer::Word("CLOSED");
        }
        if state.used.get(site).is_some_and(|(of, at)| of == step && at.elapsed() >= QUIET) {
          state.used.remove(site);
          return Answer::Word("LOOK");
        }
      }
      if Instant::now() >= until {
        return Answer::Pending;
      }
      let _ = timeout(Duration::from_millis(500), changed.changed()).await;
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::command::Action;

  fn command(action: Action) -> Command {
    Command { site: "shop".to_string(), ticket: None, action }
  }

  fn sites() -> Sites {
    HashMap::from([("shop".to_string(), Some("one".to_string()))])
  }

  async fn wait(hub: &Hub, step: &str) -> Answer {
    hub.wait("shop", Some(step.to_string())).await.0
  }

  /// A connection that a running command or a recent open tab wants is taken, and no other.
  #[tokio::test(start_paused = true)]
  async fn the_connection_is_taken_only_for_a_command_or_a_recent_tab() {
    let hub = Hub::new();
    assert!(hub.attach(HashMap::new()).is_none());
    let (id, _receive) = hub.attach(sites()).expect("an open tab wants the connection");
    assert!(!hub.finished(id));
    tokio::time::advance(NO_AGENT).await;
    assert!(hub.finished(id));
    assert!(hub.attach(sites()).is_none());
  }

  /// A restart forgets everything: the running wait goes on, the reconnected extension states its tabs, and the user's
  /// click ends the wait. A later step leaves the older wait CLOSED, and its click is not the older one's.
  #[tokio::test(start_paused = true)]
  async fn a_wait_goes_on_over_a_new_connection_and_reads_its_own_step_only() {
    let hub = Arc::new(Hub::new());
    tokio::time::advance(AWAY).await;
    assert_eq!(wait(&hub, "one").await, Answer::Pending);
    let (id, _receive) = hub.attach(sites()).expect("the tab wants the connection");
    hub.take(id, json!({"event": "used", "site": "shop", "step": "one"}));
    assert_eq!(wait(&hub, "one").await, Answer::Word("LOOK"));
    hub.take(id, json!({"event": "site", "site": "shop", "step": "two"}));
    hub.take(id, json!({"event": "used", "site": "shop", "step": "two"}));
    assert_eq!(wait(&hub, "one").await, Answer::Word("CLOSED"));
    assert_eq!(wait(&hub, "two").await, Answer::Word("LOOK"));
    hub.take(id, json!({"event": "used", "site": "shop", "step": "two"}));
    tokio::time::advance(QUIET).await;
    hub.take(id, json!({"event": "closed", "site": "shop"}));
    assert_eq!(wait(&hub, "two").await, Answer::Word("CLOSED"));
  }

  #[tokio::test(start_paused = true)]
  async fn a_stop_answers_every_command_until_the_extension_connects_again() {
    let hub = Hub::new();
    hub.stop();
    let start = Instant::now();
    tokio::time::advance(AWAY).await;
    assert_eq!(hub.run(command(Action::Text)).await, Answer::Word("STOPPED"));
    assert_eq!(wait(&hub, "one").await, Answer::Word("STOPPED"));
    assert_eq!(start.elapsed(), AWAY);
    // A connection that nothing wants is refused, and still ends the stop.
    assert!(hub.attach(HashMap::new()).is_none());
    assert_eq!(hub.run(command(Action::Text)).await, Answer::Word("OFFLINE"));
  }

  #[tokio::test(start_paused = true)]
  async fn a_stop_during_a_command_answers_stopped() {
    let hub = Arc::new(Hub::new());
    let (id, mut receive) = hub.attach(sites()).expect("the tab wants the connection");
    let running = tokio::spawn({
      let hub = Arc::clone(&hub);
      async move { hub.run(command(Action::Text)).await }
    });
    receive.recv().await.expect("the command goes out");
    hub.take(id, json!({"event": "stopped"}));
    assert_eq!(running.await.expect("the command ends"), Answer::Word("STOPPED"));
  }
}
