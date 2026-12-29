//! `home-helper access-key`: the access key, written to a file the caller names and never printed. A caller reads the
//! key from that file, so no helper's stdout or stderr carries it.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::credentials::access_key_without_server;
use charliebot_core::paths;

use super::common::{exact, failed};

/// `access-key HOME FILE`: writes `charliebot.access_key` and a newline to FILE. FILE must not exist: it is created
/// with mode `0600`, so the key is readable only by the caller's user. An unset or falsy key (such as `""`) exits 1
/// before FILE is created: an empty key would leave every access-key gate open. A key written as a 1Password reference is
/// read with `op` here, so the verb needs no running server.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let [home, file] = exact::<2>(args)?;
  let home = Path::new(&home);
  let Some(key) = access_key_without_server(home).map_err(failed)? else {
    return Err(CliExit::error(format!(
      "no charliebot.access_key in {}",
      paths::display(&home.join(CREDENTIALS_FILENAME))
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
