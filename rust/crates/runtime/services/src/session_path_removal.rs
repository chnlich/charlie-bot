//! The session-path removal hook: the one function that deletes a path inside a session's storage, registered by the
//! runtime that owns session storage. Only paths under a session's own directory go through it; a transcript written by
//! an outside CLI is removed by the disk sweep itself.
//!
//! The disk sweep's `run_files` class decides which paths to delete, and this function performs each deletion. It
//! captures the usage of a run before it removes that run's files, so a sweep never deletes usage that no capture has
//! read. The sweep reads this hook instead of importing the session crate. No package registers it yet: while none
//! does, the sweep refuses to select `run_files`.

use std::path::Path;

/// The removal of one path inside a session's storage. A file or a directory tree is removed as one entry; a symbolic
/// link is removed as a link. An error leaves the path as it was.
pub type SessionPathRemovalFn = fn(&Path) -> anyhow::Result<()>;
