//! Starts a release-trial server with a listener the helper binds and hands over.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV;

/// Binds a trial-range port, saves it in the trial config, reports it, then replaces this process with the server.
pub(super) fn serve_on_free_port(args: &[String]) -> Result<i32, String> {
  if args.len() < 4 {
    return Err("serve-on-free-port: expected MIN MAX CONFIG_PATH SERVER [SERVER_ARGS...]".to_string());
  }
  let min: u16 = args[0].parse().map_err(|error| format!("{}: {error}", args[0]))?;
  let max: u16 = args[1].parse().map_err(|error| format!("{}: {error}", args[1]))?;
  let mut last_addr_in_use = None;
  for port in min..=max {
    match TcpListener::bind(("127.0.0.1", port)) {
      Ok(listener) => return exec_server(listener, port, &args[2], &args[3], &args[4..]),
      Err(error) if error.kind() == ErrorKind::AddrInUse => last_addr_in_use = Some((port, error)),
      Err(error) => return Err(format!("binding 127.0.0.1:{port}: {error}")),
    }
  }
  match last_addr_in_use {
    Some((port, error)) => Err(format!("no free port in {min}-{max}; 127.0.0.1:{port}: {error}")),
    None => Err(format!("no free port in {min}-{max}")),
  }
}

fn exec_server(
  listener: TcpListener,
  port: u16,
  config_path: &str,
  server: &str,
  server_args: &[String],
) -> Result<i32, String> {
  update_server_port(config_path, port)?;
  let mut stdout = io::stdout().lock();
  writeln!(stdout, "trial_listener_port={port}")
    .and_then(|()| stdout.flush())
    .map_err(|error| format!("writing the trial listener port failed: {error}"))?;

  let mut command = Command::new(server);
  command.args(server_args).env(USE_INHERITED_LISTENER_ENV, "1").stdin(Stdio::from(OwnedFd::from(listener)));
  Err(format!("executing {server}: {}", command.exec()))
}

/// Saves the listener's port in the trial config before the server or its children read that config.
fn update_server_port(config_path: &str, port: u16) -> Result<(), String> {
  let path = Path::new(config_path);
  let contents = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
  let mut in_server = false;
  let mut replaced_port = false;
  let mut rendered = String::with_capacity(contents.len());
  for line in contents.split_inclusive('\n') {
    let content = line.strip_suffix('\n').unwrap_or(line);
    if !content.trim().is_empty() && !content.starts_with(' ') && !content.starts_with('\t') {
      in_server = content == "server:";
    }
    if in_server && content.starts_with("  port: ") {
      if replaced_port {
        return Err(format!("{}: server.port is declared more than once", path.display()));
      }
      rendered.push_str(&format!("  port: {port}"));
      if line.ends_with('\n') {
        rendered.push('\n');
      }
      replaced_port = true;
    } else {
      rendered.push_str(line);
    }
  }
  if !replaced_port {
    return Err(format!("{}: server.port is missing", path.display()));
  }
  fs::write(path, rendered).map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn writes_the_held_port_to_server_config() {
    let home = tempfile::tempdir().expect("the temporary home");
    let config_path = home.path().join("config.yaml");
    let original = "server:\n  host: 127.0.0.1\n  port: 0\nbackends:\n  options: []\n";
    fs::write(&config_path, original).expect("the trial config is written");

    update_server_port(config_path.to_str().expect("the config path is UTF-8"), 18673)
      .expect("the held port is written");

    assert_eq!(
      fs::read_to_string(&config_path).expect("the updated config reads"),
      original.replace("  port: 0", "  port: 18673")
    );
  }
}
