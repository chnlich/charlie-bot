//! `home-helper access-key`: the access key, written to a file the caller names and never printed. A caller reads the
//! key from that file, so no helper's stdout or stderr carries it.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::paths;

use super::common::{exact, failed};
use crate::commands::helper_shared::load_home_credentials;

/// `access-key HOME FILE`: writes `charliebot.access_key` and a newline to FILE. FILE must not exist: it is created
/// with mode `0600`, so the key is readable only by the caller's user. An unset or falsy key (such as `""`) exits 1
/// before FILE is created: an empty key would leave every access-key gate open.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let [home, file] = exact::<2>(args)?;
  let credentials = load_home_credentials(Path::new(&home)).map_err(failed)?;
  let Some(key) = credentials.access_key() else {
    return Err(CliExit::error(format!(
      "no charliebot.access_key in {}",
      paths::display(&credentials.path)
    )));
  };
  let path = Path::new(&file);
  let mut out = OpenOptions::new()
    .write(true)
    .create_new(true)
    .mode(0o600)
    .open(path)
    .map_err(|error| failed(format!("{}: {error}", paths::display(path))))?;
  writeln!(out, "{key}").map_err(|error| failed(format!("{}: {error}", paths::display(path))))
}
