//! The served root: the directory that mirrors the repository layout a server process reads its files from.
//!
//! scripts/release.sh installs each commit's `web/` tree beside its binaries, at the repository's own paths. A server
//! that runs from such a release directory reads from that directory, so a checkout or a pull in the runtime clone
//! leaves its files as they are until the next switch. A process that runs from anywhere else, such as a development
//! build or a test binary, reads the runtime clone. A reader names its file by repository path under the served root
//! (`web/templates/index.html`, or any other path the release directory holds).

use std::io;
use std::path::{Path, PathBuf};

use crate::pages::web_directory;

/// The served root of the running process: the directory of its executable when that directory holds a `web/` tree,
/// and `repo_root` otherwise. The `web/` tree marks a release directory. The executable path is the kernel's resolved
/// path, not the launch path that `launch_bin_dir` keeps for the agent PATH: a launch path through the `current` link
/// would read a later release's tree once a switch moves the link, while the resolved path keeps the tree of the binary
/// that runs.
pub fn served_root(repo_root: &Path) -> io::Result<PathBuf> {
  let exe = std::env::current_exe()?;
  let dir =
    exe.parent().ok_or_else(|| io::Error::other(format!("{} has no directory", exe.display())))?;
  if web_directory(dir).is_dir() { Ok(dir.to_path_buf()) } else { Ok(repo_root.to_path_buf()) }
}
