//! The session-api routes served on a loopback port, so a CLI test reads the events route as a production server answers
//! it.
//!
//! A server started with `drop_from_filter` removes the `from` parameter before routing. It answers each events page
//! with every message, as a server from before the filter did, so the CLI walks the pages and filters them itself.

use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use axum::extract::Request;
use axum::http::Uri;
use axum::middleware::{self, Next};
use charliebot_session_api::Handles;

/// The requests one server routed: every request, and those that read a session's events.
#[derive(Default)]
pub struct Counts {
  pub requests: AtomicUsize,
  pub events: AtomicUsize,
}

pub struct RealServer {
  pub port: u16,
  pub counts: Arc<Counts>,
}

/// Serve the routes of `handles` on a loopback port. The server runs on its own thread until the test process exits.
pub fn start(handles: &Arc<Handles>, drop_from_filter: bool) -> RealServer {
  let counts = Arc::new(Counts::default());
  let counting = Arc::clone(&counts);
  let app = charliebot_session_api::routes(handles).layer(middleware::from_fn(
    move |mut request: Request, next: Next| {
      let counts = Arc::clone(&counting);
      async move {
        counts.requests.fetch_add(1, Ordering::Relaxed);
        if request.uri().path().ends_with("/events") {
          counts.events.fetch_add(1, Ordering::Relaxed);
        }
        if drop_from_filter {
          *request.uri_mut() = without_from(request.uri());
        }
        next.run(request).await
      }
    },
  ));
  let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a loopback port binds");
  let port = listener.local_addr().expect("the bound address").port();
  listener.set_nonblocking(true).expect("the listener is non-blocking");
  thread::spawn(move || {
    let runtime =
      tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a runtime starts");
    runtime.block_on(async move {
      let listener = tokio::net::TcpListener::from_std(listener).expect("the listener registers");
      axum::serve(listener, app).await.expect("the server runs");
    });
  });
  RealServer { port, counts }
}

/// The URI with its `from` parameter removed, the path and the other parameters kept.
fn without_from(uri: &Uri) -> Uri {
  let kept: Vec<&str> = uri
    .query()
    .unwrap_or("")
    .split('&')
    .filter(|pair| !pair.is_empty() && !pair.starts_with("from="))
    .collect();
  let path_and_query = if kept.is_empty() {
    uri.path().to_string()
  } else {
    format!("{}?{}", uri.path(), kept.join("&"))
  };
  Uri::builder()
    .path_and_query(path_and_query)
    .build()
    .expect("the path and query rebuild as a URI")
}
