//! `charliebot-state-db`: the one library that opens, versions, writes and reads CharlieBot's state database,
//! `$CHARLIEBOT_HOME/state.sqlite3`. Its callers never see SQL.
//!
//! The database holds three tables of this version and no others: `session` (one row per session, `doc` the
//! exact bytes of its `metadata.json`, `facts` what the chat log states), `run` (one row per run record) and
//! `message` (one row per chat-log input, report, request and lifecycle fact). Columns this version does not
//! know survive an update, because writes name only the stored columns and the searchable fields are generated
//! columns SQLite computes from `doc` and `facts`.
//!
//! - [`StateDb::open`] is the write open: WAL, `synchronous=FULL`, this version's tables, and the `user_version`
//!   settle. [`StateDb::reader`] and [`StateReader`] are the read side: read-only connections that never wait for
//!   the writer.
//! - [`StateDb::write`] hands a job to the single writer thread and answers after its commit reaches the disk;
//!   [`StateDb::submit`] hands work in without waiting. [`Tx`] is the transaction a job runs in.
//! - [`USER_VERSION`] is the highest `PRAGMA user_version` this crate knows: 0 means the import is not complete,
//!   1 means session, run and message rows are complete, and a higher number is one a write open resets to 1 so a
//!   later version re-imports.
//! - [`FileMark`] is the one text type the `*_sig` columns store: a file's size, modification time in
//!   nanoseconds, and whether its copy is still due.

mod db;
mod digest;
mod error;
mod mark;
mod owed;
mod reader;
mod rows;
mod schema;
mod seed;
mod writer;

pub use db::{OpenOptions, StateDb};
pub use digest::rows_digest;
pub use error::{Error, Result};
pub use mark::FileMark;
pub use owed::OwedRow;
pub use reader::{StateReader, owed_run_docs, owed_session_docs, user_version};
pub use rows::{MessageRow, RunRow, SessionRow};
pub use schema::{OWED_ONLY_KIND, USER_VERSION};
pub use seed::{SeedError, SessionSeed, stream_sessions};
pub use writer::Tx;

/// The database file's name under `$CHARLIEBOT_HOME`.
pub const FILE_NAME: &str = "state.sqlite3";
