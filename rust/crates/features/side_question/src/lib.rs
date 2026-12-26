//! A side question about a manager session's work: `POST /api/sessions/{session_id}/side-question` forks the session's
//! conversation, asks the fork one question, and answers with its text and token use. Nothing is stored, and the
//! session is left as it was.

mod ask;
mod entry;
mod process;
#[cfg(test)]
mod restart_tests;

#[cfg(test)]
mod tests;

pub use entry::register;
