//! The exit notes of one foreground call: which `charliebot` commands in the call ended with a code other than 0.
//!
//! A pipe or a later command can hide such a code from the call's own exit status. The call entry holds the notes in an
//! anonymous memory file, so each call has its own and nothing is left behind however the entry ends. A command of the
//! call finds the file through [`EXIT_NOTES_ENV`] and appends one line at its exit.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};

/// Set by the call entry for the command's processes: `<call id> <path of the notes file>`.
pub const EXIT_NOTES_ENV: &str = "CHARLIEBOT_EXIT_NOTES";

/// The name of a call's memory file, before the call id.
const FILE_PREFIX: &str = "charliebot-exit-notes-";

/// The most commands that the call's last line names.
const NAMED_LIMIT: usize = 5;

/// The call entry's side of the notes.
pub struct ExitNotes {
  file: File,
  id: String,
}

impl ExitNotes {
  /// An empty notes file for the call `id`.
  pub fn open(id: &str) -> io::Result<Self> {
    let name = CString::new(format!("{FILE_PREFIX}{id}")).map_err(io::Error::other)?;
    // SAFETY: `name` is a valid NUL-terminated string.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
      return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just created and nothing else owns it.
    Ok(Self { file: unsafe { File::from_raw_fd(fd) }, id: id.to_string() })
  }

  /// The value of [`EXIT_NOTES_ENV`] for the call's command.
  pub fn env_value(&self) -> String {
    format!("{} /proc/{}/fd/{}", self.id, std::process::id(), self.file.as_raw_fd())
  }

  /// The line that names the noted commands, each once, or `None` without a note.
  pub fn line(&mut self) -> io::Result<Option<String>> {
    let mut text = String::new();
    self.file.rewind()?;
    self.file.read_to_string(&mut text)?;
    let mut named: Vec<String> = Vec::new();
    for (code, command) in text.lines().filter_map(|note| note.split_once(' ')) {
      let entry = format!("`charliebot {command}` ended with exit code {code}");
      if named.len() < NAMED_LIMIT && !named.contains(&entry) {
        named.push(entry);
      }
    }
    Ok((!named.is_empty()).then(|| {
      format!("charliebot: {}; this call's exit code 0 does not show it.", named.join(", "))
    }))
  }
}

/// Append the note that `command` ended with `code` to the file that `env_value` names. A call that has ended has no
/// file left, and then nothing is written: the path must still name this call's memory file.
pub fn append_note(env_value: &str, command: &str, code: i32) {
  let Some((id, path)) = env_value.split_once(' ') else {
    return;
  };
  let expected = format!("/memfd:{FILE_PREFIX}{id} (deleted)");
  if fs::read_link(path).is_ok_and(|target| target.as_os_str() == expected.as_str())
    && let Ok(mut file) = OpenOptions::new().append(true).open(path)
  {
    // The command is exiting, so a failed write has no caller to reach.
    let _ = file.write_all(format!("{code} {command}\n").as_bytes());
  }
}
