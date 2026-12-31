//! The reattach of a run that takes no offers.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use charliebot_services::midturn_delivery::DeliveryState;
use charliebot_store::run_records::MIDTURN_INPUT_FIFO_NAME;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use serde_json::{Value, json};

use super::reattach_resumed;

/// A review run takes no offers and has no Run id. A restart still reattaches its pipe, or the continuation its
/// codec owes would never go out.
#[tokio::test]
async fn a_run_with_no_run_id_reattaches_its_pipe_for_the_writes_its_codec_owes() {
  use charliebot_agents::acp::codec::{AcpCodec, AcpDialect, Continuation, DialectOutput};
  use std::io::Read;
  use std::os::unix::fs::OpenOptionsExt;

  struct ContinueOnce;
  impl AcpDialect for ContinueOnce {
    fn update(&mut self, _update: &Value) -> Option<DialectOutput> {
      None
    }
    fn continuation(&self, _error: &Value, _now: SystemTime, _draw: f64) -> Option<Continuation> {
      Some(Continuation::Once)
    }
  }

  let dir = tempfile::tempdir().unwrap();
  let fifo = dir.path().join(MIDTURN_INPUT_FIFO_NAME);
  nix::unistd::mkfifo(&fifo, Mode::S_IRWXU).unwrap();
  let mut reader =
    OpenOptions::new().read(true).custom_flags(OFlag::O_NONBLOCK.bits()).open(&fifo).unwrap();
  let session = Arc::new(Mutex::new(Some("session-1".to_string())));
  let state =
    DeliveryState::new("", Box::new(AcpCodec::with_dialect(session, Some(Box::new(ContinueOnce)))));
  state.set_run_dir(dir.path()).unwrap();
  state.stage_prompt("review the change").unwrap();
  state.observe(&json!({"jsonrpc": "2.0", "id": 4, "error": {"message": "refused"}})).unwrap();

  let is_alive: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| true);
  reattach_resumed(&state, true, None, &HashSet::new(), dir.path(), &is_alive).await.unwrap();

  let mut written = [0; 4096];
  let length = reader.read(&mut written).unwrap();
  assert!(String::from_utf8_lossy(&written[..length]).contains("continue"));
}
