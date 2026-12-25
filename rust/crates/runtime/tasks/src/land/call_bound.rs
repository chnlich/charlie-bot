//! The bound of one `land` call. A call runs in an agent's foreground command, which ends after 895 s and leaves no word of
//! where the call was. So the call ends itself first, and names each step on stderr before it starts it.

use std::time::Duration;

/// How long one `land` call may run.
const CALL_BOUND: Duration = Duration::from_secs(780);

/// Names on stderr the step that a `land` call starts.
pub(super) fn step(name: &str) {
  eprintln!("land: {name}");
}

/// The result of `call`, or the error of a call that did not end within its bound.
pub(super) async fn within<T>(call: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
  tokio::time::timeout(CALL_BOUND, call).await.map_err(|_| {
    anyhow::anyhow!(
      "the landing call did not end within {} s; the last `land:` line on stderr names its step",
      CALL_BOUND.as_secs()
    )
  })?
}
