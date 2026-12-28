//! `parse_ssh_config_hosts`: the aliases the panel probes, read from the operator's ssh config.
//!
//! A block is collected when its `Host` line holds a plain name (no `*`, `?` or `!`), holds no negated `!name`, and
//! the block carries a `HostName`. The first block that names an alias wins, as ssh's own first-value rule does. A
//! collected block is one host, listed under the first name it wins, and its other names resolve to that host.

use anyhow::bail;
use charliebot_core::str_methods;

/// The collected hosts of an ssh config, and every alias that names one of them.
#[derive(Debug, Default)]
pub struct SshHosts {
  hosts: Vec<(String, String)>,
  /// Each alias with the position of its host in `hosts`, in file order.
  aliases: Vec<(String, usize)>,
}

impl SshHosts {
  /// `(alias, hostname)` for every host, in file order.
  pub fn hosts(&self) -> &[(String, String)] {
    &self.hosts
  }

  /// The position in [`Self::hosts`] of the host that `alias` names.
  pub fn position(&self, alias: &str) -> Option<usize> {
    self.aliases.iter().find(|(name, _)| name == alias).map(|(_, position)| *position)
  }

  /// The alias that lists the host which `alias` names.
  pub fn listed_as(&self, alias: &str) -> Option<&str> {
    self.position(alias).map(|position| self.hosts[position].0.as_str())
  }

  /// Every alias of the host at `position`, the listed one first.
  pub fn names(&self, position: usize) -> impl Iterator<Item = &str> {
    self.aliases.iter().filter(move |(_, at)| *at == position).map(|(name, _)| name.as_str())
  }

  /// `listed`, and every other alias of each host that `listed` names.
  pub fn with_every_name(&self, listed: &[String]) -> Vec<String> {
    let mut all = listed.to_vec();
    for position in listed.iter().filter_map(|alias| self.position(alias)) {
      for name in self.names(position) {
        if !all.iter().any(|known| known == name) {
          all.push(name.to_string());
        }
      }
    }
    all
  }

  /// Adds the block's host under the names that no earlier block has won.
  fn collect(&mut self, block: &Block) {
    let Some(hostname) = block.hostname.as_ref() else {
      return;
    };
    let position = self.hosts.len();
    for name in &block.names {
      if self.position(name).is_some() {
        continue;
      }
      if self.hosts.len() == position {
        self.hosts.push((name.clone(), hostname.clone()));
      }
      self.aliases.push((name.clone(), position));
    }
  }
}

/// The hosts of `text`.
pub fn parse_hosts(text: &str) -> anyhow::Result<SshHosts> {
  let mut hosts = SshHosts::default();
  let mut block = Block::default();
  for raw_line in str_methods::splitlines(text) {
    let line = str_methods::strip(raw_line.split_once('#').map_or(raw_line, |(before, _)| before));
    if line.is_empty() {
      continue;
    }
    let separated = line.replace('=', " ");
    let tokens = str_methods::split_whitespace(&separated);
    let Some(&keyword) = tokens.first() else {
      bail!("ssh config line {line:?} has no keyword");
    };
    match keyword.to_lowercase().as_str() {
      "host" => {
        hosts.collect(&block);
        block = Block::host(&tokens[1..]);
      }
      "hostname" => {
        if let Some(value) = tokens.get(1) {
          block.hostname = Some(unquote(value).to_string());
        }
      }
      "match" => {
        hosts.collect(&block);
        block = Block::default();
      }
      _ => {}
    }
  }
  hosts.collect(&block);
  Ok(hosts)
}

/// The `Host` block being read: the plain names of its `Host` line, and its `HostName` so far.
#[derive(Default)]
struct Block {
  names: Vec<String>,
  hostname: Option<String>,
}

impl Block {
  fn host(tokens: &[&str]) -> Block {
    let patterns: Vec<&str> = tokens.iter().map(|token| unquote(token)).collect();
    let negated = patterns.iter().any(|pattern| pattern.starts_with('!'));
    let names = patterns
      .iter()
      .filter(|pattern| !negated && !pattern.contains(['*', '?', '!']))
      .map(|pattern| pattern.to_string())
      .collect();
    Block { names, hostname: None }
  }
}

/// One pair of matching quotes around the whole value comes off.
fn unquote(value: &str) -> &str {
  let bytes = value.as_bytes();
  let quoted = bytes.len() >= 2
    && (bytes[0] == b'"' || bytes[0] == b'\'')
    && bytes[0] == bytes[bytes.len() - 1];
  if quoted { &value[1..value.len() - 1] } else { value }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_plain_aliases_with_a_hostname_are_collected_first_block_wins() {
    let config = "\
# Synthetic operator config.
Host login-ok
  HostName login-ok.example.internal

Host \"login-held\"
  HostName login-held.example.internal

Host=login-eq
  HostName=login-eq.example.internal  # the separator and an inline comment

Host *.example.internal
  User synthetic-operator

Host login-pair-a login-pair-b
  HostName login-pair.example.internal

Match host login-matched
  HostName login-matched.example.internal

Host login-ok
  HostName login-ok-second.example.internal

Host login-nohost
  User synthetic-operator
";
    let hosts = parse_hosts(config).expect("the config parses");
    assert_eq!(
      hosts.hosts(),
      [
        ("login-ok".to_string(), "login-ok.example.internal".to_string()),
        ("login-held".to_string(), "login-held.example.internal".to_string()),
        ("login-eq".to_string(), "login-eq.example.internal".to_string()),
        ("login-pair-a".to_string(), "login-pair.example.internal".to_string()),
      ]
    );
    assert_eq!(hosts.listed_as("login-pair-b"), Some("login-pair-a"));
  }

  #[test]
  fn a_line_of_several_names_is_one_host_and_the_first_block_that_names_an_alias_wins() {
    let hosts = parse_hosts(
      "Host a b\n  HostName one\nHost c *.x\n  HostName two\nHost d !e\n  HostName three\n\
       Host b f\n  HostName four\n",
    )
    .expect("the config parses");
    let listed: Vec<&str> = hosts.hosts().iter().map(|(alias, _)| alias.as_str()).collect();
    assert_eq!(listed, ["a", "c", "f"]);
    assert_eq!(hosts.listed_as("b"), Some("a"));
    assert_eq!(hosts.with_every_name(&["b".to_string()]), ["b", "a"]);
    for absent in ["d", "e", "*.x"] {
      assert_eq!(hosts.listed_as(absent), None, "{absent}");
    }
  }

  #[test]
  fn a_line_of_only_separators_has_no_keyword() {
    assert!(parse_hosts("=\n").is_err());
  }
}
