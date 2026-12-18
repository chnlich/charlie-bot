use std::path::Path;

use super::error::ConfigError;

pub(super) const SERVER_PORT_KEY: &str = "server.port";

/// Replace the existing server port line before a release helper starts the server.
pub fn update_server_port(path: &Path, port: u16) -> Result<(), ConfigError> {
  let path_text = path.display().to_string();
  let contents =
    std::fs::read_to_string(path).map_err(|error| ConfigError(format!("{path_text}: {error}")))?;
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
        return Err(ConfigError(format!(
          "{path_text}: {SERVER_PORT_KEY} is declared more than once"
        )));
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
    return Err(ConfigError(format!("{path_text}: {SERVER_PORT_KEY} is missing")));
  }
  std::fs::write(path, rendered).map_err(|error| ConfigError(format!("{path_text}: {error}")))
}
