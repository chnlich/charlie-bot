//! The classification of `charliebot screenshots check` without `--dir` or `--landing`, as a binary of its own for the
//! `screenshots-status` workflow: `charliebot-web-paths --base <REV> --head <REV>` reads the changed paths on stdin,
//! one per line, and prints the same lines with the same exit codes: 0 no web page or protected path, 1 a web page
//! change, 3 a protected path. A usage or read error exits 2.

use std::future::Future;
use std::io::Read;
use std::pin::pin;
use std::process::{Command, ExitCode};
use std::task::{Context, Poll, Waker};

use charliebot_web_paths::{
  GitRead, parse_changed_paths, protected_lines, undecided_lines, web_change_lines, web_page_paths,
};

/// Git in the working directory, run to completion inside the call.
struct LocalGit;

impl GitRead for LocalGit {
  async fn read(&self, args: &[&str]) -> Result<Vec<u8>, String> {
    let command = format!("git {}", args.join(" "));
    match Command::new("git").args(args).output() {
      Ok(output) if output.status.success() => Ok(output.stdout),
      Ok(output) => {
        Err(format!("{command} failed: {}", String::from_utf8_lossy(&output.stderr).trim()))
      }
      Err(error) => Err(format!("{command} did not run: {error}")),
    }
  }
}

fn main() -> ExitCode {
  let args: Vec<String> = std::env::args().skip(1).collect();
  let [base_flag, base, head_flag, head] = args.as_slice() else {
    return usage();
  };
  if base_flag != "--base" || head_flag != "--head" {
    return usage();
  }
  let mut input = String::new();
  if let Err(error) = std::io::stdin().read_to_string(&mut input) {
    eprintln!("cannot read the changed paths from stdin: {error}");
    return ExitCode::from(2);
  }
  let changed = parse_changed_paths(&input);
  if changed.is_empty() {
    eprintln!("the changed paths on stdin are empty");
    return ExitCode::from(2);
  }
  // Every read of `LocalGit` is ready at once, so one poll finishes the decision and no async runtime is needed.
  let decision = pin!(web_page_paths(&LocalGit, Some(base), head, &changed));
  let Poll::Ready(pages) = decision.poll(&mut Context::from_waker(Waker::noop())) else {
    unreachable!("a read of LocalGit is never pending");
  };
  eprint!("{}", undecided_lines(&pages));
  if !pages.is_empty() {
    print!("{}", web_change_lines(&pages, false));
  }
  let protected = protected_lines(&changed);
  print!("{protected}");
  if !protected.is_empty() {
    ExitCode::from(3)
  } else if pages.is_empty() {
    ExitCode::SUCCESS
  } else {
    ExitCode::from(1)
  }
}

fn usage() -> ExitCode {
  eprintln!("usage: charliebot-web-paths --base <REV> --head <REV> < changed-paths");
  ExitCode::from(2)
}
