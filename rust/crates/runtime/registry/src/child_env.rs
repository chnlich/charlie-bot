//! The environment of an agent child process. It is a leaf type: the registry re-exports it, and the account contract
//! names it without importing the registry.

use std::collections::BTreeMap;

/// The environment of an agent child process.
pub type Env = BTreeMap<String, String>;
