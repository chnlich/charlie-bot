//! The probe reads of the web reply commands. A probe runs on a single-threaded runtime owned by this process. An answer
//! that the check cannot parse is read again, and a reader fault after the rereads ends the check with its error.

use std::future::Future;

use charliebot_agents::cli_host::CliHost;
use charliebot_tasks::cold_read::{self, LightProbe};
use charliebot_tasks::cold_read_reread::{self, ReadBudget};
use tokio::runtime::Builder;

/// Runs `future` to completion on a single-threaded runtime owned by this process.
pub(crate) fn block_on<T>(future: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
  let runtime = Builder::new_current_thread().enable_all().build()?;
  runtime.block_on(future)
}

/// Reads with `read` until `parse` accepts the answer, all reads within one total limit. The last refused read ends the
/// check with a reader-fault error.
pub(crate) fn read_until_answer<T>(
  read: impl FnMut(&ReadBudget) -> anyhow::Result<LightProbe>,
  parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<LightProbe> {
  cold_read_reread::read_until_readable(
    cold_read::COLD_READ_TOTAL_TIMEOUT,
    read,
    |probe| cold_read_reread::answer_fault(probe.answer.as_deref(), &parse),
    |tries, reason| anyhow::anyhow!("cold-read reader fault after {tries} reads: {reason}"),
  )
}

/// One cold-read probe of a status or reply check, read until `parse` accepts its answer.
pub(crate) fn read_probe<T>(
  host: &CliHost,
  prompt: &str,
  system_prompt: &str,
  parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<LightProbe> {
  read_until_answer(|budget| block_on(cold_read::run_probe_within(host, prompt, system_prompt, budget)), parse)
}
