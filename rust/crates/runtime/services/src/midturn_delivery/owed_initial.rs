//! The initial writes of a taken-over run whose agent never received them.

use super::{DeliveryState, Writer, send};

impl DeliveryState {
  /// Writes what the codec found owed, if anything. The setup goes first and unlogged, as the handshake wrote it: the
  /// input log's first key must stay the initial prompt's. A failed setup write stops the prompt, which would
  /// otherwise run without it.
  pub(super) async fn write_owed_initial(&self, writer: &mut Writer) -> anyhow::Result<()> {
    let owed = self.codec.lock().expect("mid-turn codec mutex is not poisoned").take_owed_initial();
    let Some(owed) = owed else { return Ok(()) };
    if let Some(setup) = owed.setup {
      send(writer, &setup).await?;
    }
    self.write_prompt_line(writer, &owed.prompt).await
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Arc;

  use serde_json::Value;
  use tokio::io::AsyncReadExt;

  use super::super::{
    DeliveryState, EncodedInput, MidturnCodec, Observed, OwedInitial, logged_keys,
  };

  /// A codec that owes `owed` and writes the prompt as one line named `run`.
  struct OwingCodec {
    owed: Option<OwedInitial>,
  }

  impl MidturnCodec for OwingCodec {
    fn encode_prompt(&mut self, prompt: &str) -> anyhow::Result<EncodedInput> {
      Ok(EncodedInput { key: "run".to_string(), line: format!("{prompt}\n").into_bytes() })
    }

    fn encode_input(&mut self, _: &str, _: &str) -> anyhow::Result<Option<EncodedInput>> {
      Ok(None)
    }

    fn take_owed_initial(&mut self) -> Option<OwedInitial> {
      self.owed.take()
    }

    fn write_failed(&mut self, _: &str) {}

    fn observe(&mut self, _: &Value) -> anyhow::Result<Observed> {
      Ok(Observed { events: Vec::new(), signals: Vec::new() })
    }

    fn turn_may_end(&self) -> bool {
      false
    }

    fn resume(&mut self, _: &[String], _: &Path, _: u64) -> anyhow::Result<()> {
      Ok(())
    }

    fn restore_undelivered(&mut self, _: &[String]) -> anyhow::Result<()> {
      Ok(())
    }
  }

  /// The bytes a reattach writes for a codec that owes `owed`, and the keys it logs.
  async fn reattach(owed: Option<OwedInitial>) -> (String, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let state = DeliveryState::new("run-owed-initial", Box::new(OwingCodec { owed }));
    state.set_run_dir(dir.path()).unwrap();
    let (stdin, mut agent) = tokio::io::duplex(4096);
    state.reattach_stdin(Box::new(stdin), Arc::new(|| false)).await.unwrap();
    drop(state);
    let mut written = String::new();
    agent.read_to_string(&mut written).await.unwrap();
    (written, logged_keys(dir.path()).unwrap())
  }

  #[tokio::test]
  async fn a_reattach_writes_the_owed_setup_before_the_owed_prompt() {
    let owed = OwedInitial {
      setup: Some(b"the setup line\n".to_vec()),
      prompt: "the framed prompt".to_string(),
    };
    let (written, keys) = reattach(Some(owed)).await;
    assert_eq!(written, "the setup line\nthe framed prompt\n");
    assert_eq!(keys, ["run"], "only the prompt is ledgered");
  }

  #[tokio::test]
  async fn a_reattach_without_an_owed_initial_writes_no_prompt() {
    let (written, keys) = reattach(None).await;
    assert!(written.is_empty());
    assert!(keys.is_empty());
  }
}
