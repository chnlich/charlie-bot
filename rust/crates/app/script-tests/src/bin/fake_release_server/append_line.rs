//! Every append the stand-in makes to a file. It serves requests at the same time, so each append is one write.

use std::fmt::Display;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

/// Appends `line` and a newline to `path`, creating the file when it is absent.
pub(crate) fn append_line(path: &Path, line: impl Display) -> io::Result<()> {
  // `writeln!` on the file itself would make one write for each piece of the format string.
  let line = format!("{line}\n");
  OpenOptions::new().create(true).append(true).open(path)?.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::thread;

  use super::append_line;

  #[test]
  fn test_lines_appended_at_once_stay_whole() {
    const THREADS: usize = 8;
    const LINES: usize = 500;
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("calls.log");

    thread::scope(|scope| {
      for thread in 0..THREADS {
        let path = &path;
        scope.spawn(move || {
          for line in 0..LINES {
            append_line(path, format_args!("{thread} {line}")).expect("append a line");
          }
        });
      }
    });

    let log = fs::read_to_string(&path).expect("the log");
    let mut read: Vec<&str> = log.lines().collect();
    let mut sent: Vec<String> = (0..THREADS)
      .flat_map(|thread| (0..LINES).map(move |line| format!("{thread} {line}")))
      .collect();
    read.sort_unstable();
    sent.sort_unstable();
    assert_eq!(read, sent);
  }
}
