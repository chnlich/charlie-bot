//! `outbound-guard`: the internal subcommand the agent `gh` wrapper runs before a text-carrying write.
//!
//! Arguments: `<owner>/<repo> <file>`, where the list holds one `field<TAB>path` line per text the
//! write sends. The check reads the repository's visibility — a private repository passes — then scans the texts
//! with the shared leak scanner: a credential refuses the write and a private name warns on stderr. Exit 0 passes,
//! the report's warning and notice already printed; exit 1 refuses, with the reason on stderr.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::exit;

use charliebot_core::home::charliebot_home_dir;
use charliebot_tasks::outbound;
use tokio::runtime::Builder;

/// Run the check and exit with the code the wrapper reads.
pub fn main(args: &[OsString]) {
  let code = match execute(args) {
    Ok(code) => code,
    Err(error) => {
      eprintln!("outbound-guard: {error:#}");
      1
    }
  };
  exit(code);
}

fn execute(args: &[OsString]) -> anyhow::Result<i32> {
  let [repo, list] = args else {
    eprintln!("usage: outbound-guard <owner>/<repo> <file>");
    return Ok(2);
  };
  let home = charliebot_home_dir().map_err(|error| anyhow::anyhow!("{error}"))?;
  let runtime = Builder::new_current_thread().enable_all().build()?;
  match runtime.block_on(outbound::check_texts(
    &home,
    &repo.to_string_lossy(),
    &PathBuf::from(list),
  )) {
    Ok(()) => Ok(0),
    Err(error) => {
      eprintln!("{error:#}");
      eprintln!("outbound-guard: nothing was sent");
      Ok(1)
    }
  }
}
