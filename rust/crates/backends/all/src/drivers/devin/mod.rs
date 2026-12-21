//! The `devin` backend type: the Devin CLI's ACP server on stdio, one session per turn with bypass permissions. The
//! initial prompt and each mid-turn message are `session/prompt` requests, and the output streams to the raw log. A
//! run directory a pre-ACP print-mode process left (`final_stdout.context.json`) keeps the old `--print`/`--export`
//! path so its turn still materializes. Token usage comes from CharlieBot's run logs. Subscription quota reads use
//! the Devin status endpoint.

mod account_provider;
mod acp;
mod api;
mod devin_cli;
mod export;
mod factory;
mod lifecycle;
mod logins;
mod options;
pub(crate) mod preamble;
mod quota_state;
mod usage_quota;

pub use api::{PACKAGE, USAGE_SOURCE, register, register_with_host};
