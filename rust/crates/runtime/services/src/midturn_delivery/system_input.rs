//! The writes a codec owes the agent on its own, through the same stdin and input log as user input. They carry no
//! input ids, so no `input_delivered` event names them.

use std::sync::atomic::Ordering;

use anyhow::{Context, bail};

use super::{DeliveryState, LedgerLine, Writer, send};

impl DeliveryState {
  /// Names each logged system write to the codec. The first record is the initial prompt; a later record with no
  /// inputs is a system write.
  pub(super) fn restore_system_inputs(&self, logged: &[LedgerLine]) -> anyhow::Result<()> {
    let mut codec = self.codec.lock().expect("mid-turn codec mutex is not poisoned");
    for line in logged.iter().skip(1).filter(|line| line.inputs.is_empty()) {
      codec.restore_system_input(&line.key)?;
    }
    Ok(())
  }

  /// Writes every system input the codec owes. A state that holds no stdin keeps them owed until a later call, and a
  /// closed or released input takes none.
  pub(super) async fn write_system_inputs(&self, writer: &mut Writer) -> anyhow::Result<()> {
    if writer.stdin.is_none() || writer.closed || self.released.load(Ordering::Acquire) {
      return Ok(());
    }
    loop {
      let encoded =
        self.codec.lock().expect("mid-turn codec mutex is not poisoned").take_system_input()?;
      let Some(encoded) = encoded else {
        return Ok(());
      };
      if writer.exited.as_ref().is_some_and(|exited| exited()) {
        self.write_failed(&encoded.key);
        bail!("Run {}: the agent exited before the system input was written", self.run_id);
      }
      let previous_len = match self.log_write(&encoded.key, Vec::new()) {
        Ok(previous_len) => previous_len,
        Err(error) => {
          self.write_failed(&encoded.key);
          return Err(error);
        }
      };
      if let Err(error) = send(writer, &encoded.line).await {
        let rollback = self.rollback_write(&encoded.key, previous_len);
        self.write_failed(&encoded.key);
        rollback.with_context(|| format!("writing a system input failed: {error:#}"))?;
        return Err(error.context(format!("Run {}: writing a system input failed", self.run_id)));
      }
    }
  }
}
