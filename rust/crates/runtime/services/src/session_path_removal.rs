//! The session-path removal hook: the one function that deletes a path inside a session's storage, registered once at
//! server startup by the package that owns the usage capture.
//!
//! The disk sweep's `run_files` class decides which paths to delete, and this function performs each deletion. The
//! function checks, before it removes a path, that the usage of the path's run is captured, so a sweep never deletes
//! usage that no capture has read. The sweep reads this hook instead of importing the package that registers it. While
//! none is registered, the sweep refuses to select `run_files`.

use std::path::Path;

/// The removal of one path inside the sessions of the profile home `home`. The path must lie in a run directory of a
/// session under that home. A file or a directory tree is removed as one entry; a symbolic link is removed as a link.
/// An error leaves the path as it was.
pub type SessionPathRemovalFn = fn(home: &Path, path: &Path) -> anyhow::Result<()>;
