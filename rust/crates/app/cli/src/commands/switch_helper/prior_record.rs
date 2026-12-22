//! The prior switch's record, as the next switch's check A reads it: the server stop the record holds, and the server
//! logs that the stop led to. Each subcommand prints what it finds and nothing else, so a caller that finds nothing
//! gets an empty string.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use charliebot_cli_common::exit::CliExit;
use chrono::{Local, NaiveDateTime, TimeZone as _};
use regex::Regex;

use super::common::{exact, failed};

/// A switch's stop line: `stopping the old server` when the stop signalled a server, `no server listens` when it found
/// none. Both lines carry the millisecond timestamp the record writes.
const STOP_PATTERN: &str = concat!(
  r"^[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3} switch: ",
  r"(stopping the old server, |no server listens on port )"
);

/// A switch's `stopping the old server` line, written before the switch signals the old server. Captures its timestamp.
const SERVER_STOP_PATTERN: &str = r"^([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}) switch: stopping the old server, ";

/// A server log's launch line, which the launcher writes at each launch.
const LAUNCH_PATTERN: &str =
  r"^[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3} launcher: implementation=";

/// `prior-stop-line LOG`: the record's last server stop, as its timestamped line. Prints nothing when the record holds
/// neither kind of stop, which means the prior switch stopped no server.
pub fn stop_line(args: &[OsString]) -> Result<(), CliExit> {
  let [log] = exact::<1>(args)?;
  let text = fs::read_to_string(&log).map_err(|error| failed(format!("read {log}: {error}")))?;
  let stop = Regex::new(STOP_PATTERN).map_err(|error| failed(error.to_string()))?;
  if let Some(line) = text.lines().rev().find(|line| stop.is_match(line)) {
    println!("{line}");
  }
  Ok(())
}

/// The time of a switch log's last `stopping the old server` line, in microseconds since the Unix epoch. The stamp is
/// the host's local clock, as `date` writes it. `None` when the log holds no such line, which means the switch
/// signalled no server. A stamp that the local clock does not hold (one inside a daylight-saving gap) is an error.
pub(crate) fn old_server_stop_micros(log: &Path) -> Result<Option<i64>> {
  let text = fs::read_to_string(log).with_context(|| format!("read {}", log.display()))?;
  let stop = Regex::new(SERVER_STOP_PATTERN)?;
  let Some(captures) = text.lines().rev().find_map(|line| stop.captures(line)) else {
    return Ok(None);
  };
  let stamp = &captures[1];
  let naive = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S%.3f")
    .with_context(|| format!("the stop stamp {stamp} in {}", log.display()))?;
  let local = Local
    .from_local_datetime(&naive)
    .earliest()
    .with_context(|| format!("the stop stamp {stamp} in {} is not a local time", log.display()))?;
  Ok(Some(local.timestamp_micros()))
}

/// `new-server-logs DIR START`: each server log in DIR that holds a launch at or after START (`YYYYMMDDHHMMSSmmm`)
/// and whose name is no later than the current second, one per line in name order. Prints nothing when no server
/// launched in that span. A log with no launch line is an error: it is named on stderr and the command exits 1.
pub fn new_server_logs(args: &[OsString]) -> Result<(), CliExit> {
  let [dir, start] = exact::<2>(args)?;
  for server in server_logs_after(Path::new(&dir), &start).map_err(failed)? {
    println!("{}", server.display());
  }
  Ok(())
}

fn server_logs_after(dir: &Path, start: &str) -> Result<Vec<PathBuf>> {
  let end: u64 = Local::now().format("%Y%m%d%H%M%S").to_string().parse()?;
  let start_second: u64 =
    start.get(..start.len().min(14)).unwrap_or(start).parse().context("the start stamp")?;
  let mut servers = Vec::new();
  for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
    let path = entry?.path();
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
    if name.starts_with("server_") && name.ends_with(".log") {
      servers.push(path);
    }
  }
  servers.sort();
  let mut launched = Vec::new();
  for server in servers {
    // A log's name carries its launch's second, a coarse filter on the candidates; the launch lines decide.
    let Some(second) = server_second(&server) else { continue };
    if second < start_second || second > end {
      continue;
    }
    let start_stamp = start.parse::<u64>().context("the start stamp")?;
    if launch_stamps(&server)?.into_iter().any(|launch| launch >= start_stamp) {
      launched.push(server);
    }
  }
  Ok(launched)
}

/// The launch second a server log's name carries: `server_YYYYMMDD_HHMMSS.log` reads as `YYYYMMDDHHMMSS`. A name
/// that carries no number reads as none.
fn server_second(server: &Path) -> Option<u64> {
  let name = server.file_name()?.to_str()?;
  let stem = name.strip_prefix("server_")?.strip_suffix(".log")?;
  stem.replace('_', "").parse().ok()
}

/// The launch time of each launch in a server log, to the millisecond, in file order. A log with no launch line is an
/// error: it is named in the message, not skipped.
fn launch_stamps(server: &Path) -> Result<Vec<u64>> {
  let text = fs::read_to_string(server).with_context(|| format!("read {}", server.display()))?;
  let launch = Regex::new(LAUNCH_PATTERN)?;
  let mut stamps = Vec::new();
  for line in text.lines().filter(|line| launch.is_match(line)) {
    let digits: String = line.chars().take(23).filter(char::is_ascii_digit).collect();
    stamps.push(digits.parse()?);
  }
  if stamps.is_empty() {
    bail!("check A: server log {} holds no launch line", server.display());
  }
  Ok(stamps)
}
