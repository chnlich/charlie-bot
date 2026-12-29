//! `web/features/github`: the `charliebot github` command group, its draft-target validation, and the sender that
//! opens a draft pull request or posts a comment with the operator's own token. The token command comes from the
//! core config's `github:` section, which this crate does not own. `listen` makes a pull request a listener place.

pub mod cli;
mod draft;
mod entry;
pub mod listen;
mod target;
mod verdict_line;
#[cfg(test)]
mod verdict_words_tests;

pub use entry::register;
