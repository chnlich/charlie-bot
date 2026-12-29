//! Only the CLI opts into ignoring closed pipes on prints. Checked writes still report errors.

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable() {
  ENABLED.store(true, Ordering::Relaxed);
}

pub fn enabled() -> bool {
  ENABLED.load(Ordering::Relaxed)
}

pub fn print(args: Arguments<'_>) {
  if let Err(error) = io::stdout().write_fmt(args)
    && error.kind() != ErrorKind::BrokenPipe
  {
    panic!("failed printing to stdout: {error}");
  }
}

pub fn eprint(args: Arguments<'_>) {
  if let Err(error) = io::stderr().write_fmt(args)
    && error.kind() != ErrorKind::BrokenPipe
  {
    panic!("failed printing to stderr: {error}");
  }
}

/// The flush after a print: the failed print keeps its bytes buffered, so a plain flush reports the closed pipe again.
pub fn flush() -> io::Result<()> {
  match io::stdout().flush() {
    Err(error) if enabled() && error.kind() == ErrorKind::BrokenPipe => Ok(()),
    result => result,
  }
}

/// Shared crates keep standard printing until the CLI enables closed-pipe handling.
#[macro_export]
macro_rules! print {
  ($($arg:tt)*) => {
    if $crate::cli_output::enabled() {
      $crate::cli_output::print(format_args!($($arg)*))
    } else {
      std::print!($($arg)*)
    }
  };
}

#[macro_export]
macro_rules! println {
  () => { $crate::print!("\n") };
  ($($arg:tt)*) => { $crate::print!("{}\n", format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! eprint {
  ($($arg:tt)*) => {
    if $crate::cli_output::enabled() {
      $crate::cli_output::eprint(format_args!($($arg)*))
    } else {
      std::eprint!($($arg)*)
    }
  };
}

#[macro_export]
macro_rules! eprintln {
  () => { $crate::eprint!("\n") };
  ($($arg:tt)*) => { $crate::eprint!("{}\n", format_args!($($arg)*)) };
}
