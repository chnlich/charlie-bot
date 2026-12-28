//! The write of composed user inputs to the live stdin, shared by an offer and by the inputs that a wait held.

use super::{DeliveryState, Writer, send};

impl DeliveryState {
  /// Writes each input not yet attempted, adding its id to `written`.
  pub(super) async fn write_inputs(
    &self,
    writer: &mut Writer,
    inputs: Vec<(String, String)>,
    written: &mut Vec<String>,
  ) -> anyhow::Result<()> {
    for (input_id, content) in inputs {
      if self
        .ledger
        .lock()
        .expect("mid-turn ledger mutex is not poisoned")
        .attempted_inputs
        .contains(&input_id)
      {
        continue;
      }
      let encoded = {
        let mut codec = self.codec.lock().expect("mid-turn codec mutex is not poisoned");
        // A refusal can arrive between two writes of the same batch.
        if codec.system_input_wait().is_some() {
          let mut held = self.held.lock().expect("mid-turn held mutex is not poisoned");
          if !held.iter().any(|(id, _)| *id == input_id) {
            held.push((input_id, content));
          }
          continue;
        }
        codec.encode_input(&input_id, &content)?
      };
      let Some(encoded) = encoded else {
        // The codec takes no more input in this turn, so this input and the rest wait for the next turn.
        break;
      };
      self
        .ledger
        .lock()
        .expect("mid-turn ledger mutex is not poisoned")
        .attempted_inputs
        .insert(input_id.clone());
      let previous_len = match self.log_write(&encoded.key, vec![input_id.clone()]) {
        Ok(previous_len) => previous_len,
        Err(error) => {
          self.write_failed(&encoded.key);
          return Err(error);
        }
      };
      if let Err(error) = send(writer, &encoded.line).await {
        let rollback = self.rollback_write(&encoded.key, previous_len);
        self.write_failed(&encoded.key);
        if let Err(rollback_error) = rollback {
          return Err(anyhow::anyhow!(
            "writing input {} failed: {error:#}; rolling back its input-log record failed: {rollback_error:#}",
            input_id
          ));
        }
        return Err(error);
      }
      written.push(input_id);
    }
    Ok(())
  }
}
