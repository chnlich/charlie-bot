//! The machinery the drivers share: the account provider a single-login backend builds, the subprocess CLI driver and
//! its backend adapter, the lifecycle of a backend that takes live input, the readers of option fields, the registration
//! of a backend type, the file walk of the usage readers, and the option builder the drivers' tests share.

pub mod accounts;
pub mod cli_driver;
pub mod gated_run_lifecycle;
pub mod ndjson;
pub mod options;
pub mod quota;
pub mod register;
#[cfg(test)]
pub mod test_support;
pub mod usage_io;
