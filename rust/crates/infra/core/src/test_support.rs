//! The fixtures every crate's tests share. A test that reads rendered log lines uses [`LogCapture`]; a test that reads
//! event fields installs [`RecordedEvents`], or implements [`EventSink`] itself, with [`install_events`]. A test that
//! runs a turn or reads a registered package builds its configuration with [`synthetic_config`].
//!
//! One global subscriber serves every thread and never changes; a capture is a thread-local sink that the subscriber's
//! fmt writer or event layer consults. A scoped `set_default` per capture would not do: tracing-core 0.1.36 has one
//! registered dispatcher. That dispatcher computes a new call site's cached interest from the registering thread's
//! default alone. A call site first reached on a thread with no subscriber then caches `never` for every thread.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};

use tokio::net::TcpSocket;
use tracing::Event;
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

use crate::accounts::AccountsConfig;
use crate::config::{
  BackendsConfig, CallsConfig, CharlieBotConfig, PathsConfig, RemoteRunConfig, Sections,
  ServerConfig, TelegramConfig, UiConfig,
};
use crate::linear_config::LinearConfig;

thread_local! {
  /// The capture this thread installed. One thread holds one capture at a time; a thread without one logs nowhere.
  static CURRENT: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

static SUBSCRIBER: Once = Once::new();

/// What a thread installed: rendered lines into a [`LogCapture`], or raw events into an [`EventSink`].
#[derive(Clone)]
enum Capture {
  Text(LogCapture),
  Events(Arc<dyn EventSink>),
}

/// The text one test thread logs between [`LogCapture::install`] and the drop of its guard.
#[derive(Clone, Default)]
pub struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl LogCapture {
  /// Routes the current thread's events into this capture until the returned guard drops.
  pub fn install(&self) -> CaptureGuard {
    install_capture(Capture::Text(self.clone()))
  }

  /// The text captured so far.
  pub fn text(&self) -> String {
    String::from_utf8_lossy(&self.0.lock().expect("log capture is not poisoned")).into_owned()
  }
}

impl Write for LogCapture {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    self.0.lock().expect("log capture is not poisoned").extend_from_slice(buf);
    Ok(buf.len())
  }

  fn flush(&mut self) -> io::Result<()> {
    Ok(())
  }
}

/// A test's receiver of structured events: the subscriber hands each event on the installing thread to the sink while
/// it emits, and the sink visits the fields it reads.
pub trait EventSink {
  /// The record of one event.
  fn event(&self, event: &Event<'_>);
}

/// The events one test thread records: for each event, its field names and each field's Debug text, in arrival order.
#[derive(Clone, Default)]
pub struct RecordedEvents(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

impl RecordedEvents {
  /// The events recorded so far, oldest first.
  pub fn events(&self) -> Vec<BTreeMap<String, String>> {
    self.0.lock().expect("the recorder lock").clone()
  }
}

impl EventSink for RecordedEvents {
  fn event(&self, event: &Event<'_>) {
    let mut fields = BTreeMap::new();
    event.record(&mut FieldText(&mut fields));
    self.0.lock().expect("the recorder lock").push(fields);
  }
}

struct FieldText<'a>(&'a mut BTreeMap<String, String>);

impl Visit for FieldText<'_> {
  fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
    self.0.insert(field.name().to_string(), format!("{value:?}"));
  }
}

/// Routes the current thread's events into `sink` until the returned guard drops.
pub fn install_events(sink: Arc<dyn EventSink>) -> CaptureGuard {
  install_capture(Capture::Events(sink))
}

fn install_capture(capture: Capture) -> CaptureGuard {
  SUBSCRIBER.call_once(|| {
    let subscriber = tracing_subscriber::registry()
      .with(
        tracing_subscriber::fmt::layer()
          .with_ansi(false)
          .with_writer(ThreadText)
          .with_filter(LevelFilter::INFO),
      )
      .with(EventDispatch);
    tracing::subscriber::set_global_default(subscriber)
      .expect("the capture subscriber is the only global default");
  });
  // A thread that reached a call site before the global default existed cached `never` there, and that store can
  // land after the `set_global_default` runs. Rebuilding on every install, before the test emits, recovers such a
  // call site.
  tracing::callsite::rebuild_interest_cache();
  CaptureGuard(CURRENT.with(|slot| slot.replace(Some(capture))))
}

/// Restores the capture that was current on this thread before the install.
pub struct CaptureGuard(Option<Capture>);

impl Drop for CaptureGuard {
  fn drop(&mut self) {
    CURRENT.with(|slot| slot.replace(self.0.take()));
  }
}

/// The writer the fmt layer asks for on each event: the emitting thread's text capture, or nowhere if it has none.
struct ThreadText;

impl<'a> MakeWriter<'a> for ThreadText {
  type Writer = Box<dyn Write>;

  fn make_writer(&'a self) -> Self::Writer {
    match CURRENT.with(|slot| slot.borrow().clone()) {
      Some(Capture::Text(capture)) => Box::new(capture),
      _ => Box::new(io::sink()),
    }
  }
}

/// The layer that hands each event to the emitting thread's event sink, if it installed one.
struct EventDispatch;

impl<S: Subscriber> Layer<S> for EventDispatch {
  fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
    let sink = CURRENT.with(|slot| match slot.borrow().as_ref() {
      Some(Capture::Events(sink)) => Some(Arc::clone(sink)),
      _ => None,
    });
    if let Some(sink) = sink {
      sink.event(event);
    }
  }
}

/// A loopback port a test holds for its whole run: a socket bound to it that never listens, so a
/// connect is refused and the kernel gives the port to no one else. A port picked by binding and
/// releasing a listener can be taken by a parallel test before the refused connection runs; this
/// socket keeps it. The port frees when the value drops.
pub struct HeldPort {
  _socket: TcpSocket,
  addr: SocketAddr,
}

impl HeldPort {
  /// Binds `127.0.0.1:0` without listening and holds the port until the returned value drops.
  pub fn bind() -> HeldPort {
    let socket = TcpSocket::new_v4().expect("a loopback socket opens");
    socket.bind("127.0.0.1:0".parse().expect("a loopback address")).expect("a loopback port binds");
    let addr = socket.local_addr().expect("the bound socket names its address");
    HeldPort { _socket: socket, addr }
  }

  /// The held port number.
  pub fn port(&self) -> u16 {
    self.addr.port()
  }

  /// The held address, `127.0.0.1:<port>`.
  pub fn addr(&self) -> SocketAddr {
    self.addr
  }
}

/// The synthetic configuration a test runs a turn or reads a registered package against: the given profile home,
/// fixed synthetic paths and no backend entry.
pub fn synthetic_config(home: impl Into<PathBuf>) -> CharlieBotConfig {
  CharlieBotConfig {
    charliebot_home: home.into(),
    headless_chrome_bin: "/synthetic/bin/chrome".to_string(),
    timezone: "UTC".to_string(),
    server: ServerConfig {
      host: "127.0.0.1".to_string(),
      port: 18650,
      subprocess_buffer_limit_mb: 1,
      session_memory_max_mb: 0,
      session_swap_max_mb: 0,
      public_url: None,
      session_tasks_max: 0,
      min_free_disk_gib: 0,
      enable_session_cpu_weight: true,
      enable_session_io_weight: true,
      enable_local_work_guard: false,
      backend_check_exempt_files: Vec::new(),
      enable_foreground_guard_alert: false,
      enable_offline_shell: false,
    },
    paths: PathsConfig {
      workspace_dirs: Vec::new(),
      worktree_dir: "/synthetic/worktrees".to_string(),
      scratch_dir: "/synthetic/scripts".to_string(),
    },
    backends: BackendsConfig {
      routing: None,
      options: Vec::new(),
      pools: Vec::new(),
      calls: CallsConfig::default(),
    },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    telegram: TelegramConfig { chat_id: None },
    remote_run: RemoteRunConfig::default(),
    github: Default::default(),
    linear: LinearConfig::default(),
    accounts: AccountsConfig::default(),
    sections: Sections::default(),
  }
}

#[cfg(test)]
mod tests {
  use std::io::ErrorKind;
  use std::net::{TcpListener, TcpStream};

  use super::HeldPort;

  /// While the helper holds the port, a second bind to it fails and a connect to it is refused.
  #[test]
  fn a_held_port_refuses_a_second_bind_and_a_connect() {
    let held = HeldPort::bind();

    let bind = TcpListener::bind(("127.0.0.1", held.port()));
    assert_eq!(bind.err().map(|error| error.kind()), Some(ErrorKind::AddrInUse));

    let connect = TcpStream::connect(held.addr());
    assert_eq!(connect.err().map(|error| error.kind()), Some(ErrorKind::ConnectionRefused));
  }
}
