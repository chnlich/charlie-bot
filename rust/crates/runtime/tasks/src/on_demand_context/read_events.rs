//! The one parser of the tool uses in a session's chat events. It reads the `Skill`, `Read` and `Bash` tool uses of an
//! assistant event, and it resolves the reads that the on-demand context engine matches: a `Skill` call names a skill,
//! a `Read` call or a `Bash` file read names a file, and a `charliebot memory query --topic <t>` call names a topic or one
//! `<topic>/<slug>` entry.
//! The compaction context reads its `SKILL.md` filter from [`tool_uses`] too, so no second scanner exists.

use std::fs;
use std::path::{Path, PathBuf};

use charliebot_core::event_types::{
  ASSISTANT, MESSAGE_CONTENT_POINTER, READ_TOOL, SHELL_TOOL, SKILL_TOOL, TOOL_INPUT_FILE_PATH,
  TOOL_USE,
};
use charliebot_core::running_release::BINARY_NAME;
use serde_json::Value;

/// The commands whose file operands the engine reads as file reads.
const SHELL_READ_COMMANDS: [&str; 7] = ["cat", "head", "tail", "less", "bat", "nl", "sed"];

/// One tool use of an assistant event, as the tool named it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolUse {
  /// A `Skill` call, with the skill name from its `skill` or `skill_name` input.
  Skill(String),
  /// A `Read` call, with the `file_path` input as written.
  Read(String),
  /// A `Bash` call, with the `command` input as written.
  Shell(String),
}

/// One read that a tool use performed, resolved for matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolRead {
  /// A `Skill` call that named the skill.
  Skill(String),
  /// A read of an existing file, with the canonical path.
  File(PathBuf),
  /// A `charliebot memory query --topic <value>` call that is not index-only. The value is a topic or `<topic>/<slug>`.
  MemoryTopic(String),
}

/// The tool uses of one chat event, in block order. An event that is not an assistant message has none.
pub fn tool_uses(event: &Value) -> Vec<ToolUse> {
  if event.get("type").and_then(Value::as_str) != Some(ASSISTANT) {
    return Vec::new();
  }
  let Some(blocks) = event.pointer(MESSAGE_CONTENT_POINTER).and_then(Value::as_array) else {
    return Vec::new();
  };
  blocks
    .iter()
    .filter(|block| block.get("type").and_then(Value::as_str) == Some(TOOL_USE))
    .filter_map(|block| {
      let input = block.get("input")?.as_object()?;
      match block.get("name")?.as_str()? {
        SKILL_TOOL => {
          // The first non-empty name of `skill`, then `skill_name`.
          let name = [input.get("skill"), input.get("skill_name")]
            .into_iter()
            .flatten()
            .find_map(|value| value.as_str().filter(|name| !name.is_empty()))?;
          Some(ToolUse::Skill(name.to_string()))
        }
        READ_TOOL => {
          input.get(TOOL_INPUT_FILE_PATH)?.as_str().map(|path| ToolUse::Read(path.to_string()))
        }
        SHELL_TOOL => {
          input.get("command")?.as_str().map(|command| ToolUse::Shell(command.to_string()))
        }
        _ => None,
      }
    })
    .collect()
}

/// One read as the tool use names it, before the file check of [`resolve`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Candidate {
  /// A `Skill` call that named the skill.
  Skill(String),
  /// A path that a `Read` call or a `Bash` file read named.
  File(PathBuf),
  /// A memory query's topic or `<topic>/<slug>`.
  MemoryTopic(String),
}

/// The reads one chat event names, whether or not their files exist.
pub fn candidates(event: &Value) -> Vec<Candidate> {
  let mut found = Vec::new();
  for tool_use in tool_uses(event) {
    match tool_use {
      ToolUse::Skill(name) => found.push(Candidate::Skill(name)),
      ToolUse::Read(path) => found.push(Candidate::File(PathBuf::from(path))),
      ToolUse::Shell(command) => {
        found.extend(shell_file_reads(&command).into_iter().map(Candidate::File));
        found.extend(shell_memory_topics(&command).into_iter().map(Candidate::MemoryTopic));
      }
    }
  }
  found
}

/// The read a candidate performed. A path that does not exist is not a read, because the tool itself failed; a relative
/// path names no file without a working directory, so it is not a read either.
pub fn resolve(candidate: &Candidate) -> Option<ToolRead> {
  match candidate {
    Candidate::Skill(name) => Some(ToolRead::Skill(name.clone())),
    Candidate::File(path) => existing_file(path).map(ToolRead::File),
    Candidate::MemoryTopic(value) => Some(ToolRead::MemoryTopic(value.clone())),
  }
}

/// The reads of one chat event that the engine matches.
#[cfg(test)]
pub fn reads(event: &Value) -> Vec<ToolRead> {
  candidates(event).iter().filter_map(resolve).collect()
}

/// The canonical path of `path` when it is an absolute path to an existing regular file. A relative path names no file,
/// because it resolves against a working directory that this parser does not know.
fn existing_file(path: &Path) -> Option<PathBuf> {
  if !path.is_absolute() {
    return None;
  }
  fs::canonicalize(path).ok().filter(|canonical| canonical.is_file())
}

/// The paths that a `Bash` command reads through one of the reading commands. The working directory starts unknown and
/// follows each `cd <dir>`; a relative operand is a file read only once an absolute `cd` has set the directory, so an
/// operand after a relative `cd` alone names no file. A segment whose words do not split (unbalanced quotes) names no
/// file.
fn shell_file_reads(command: &str) -> Vec<PathBuf> {
  let mut cwd: Option<PathBuf> = None;
  let mut files = Vec::new();
  for segment in split_segments(command) {
    let Some(words) = shlex::split(&segment) else { continue };
    let Some(program) = words.first().map(String::as_str) else { continue };
    if program == "cd" {
      if let Some(target) = words.get(1).and_then(|word| expand_env(word)) {
        let target = PathBuf::from(target);
        cwd = Some(match cwd {
          Some(base) if target.is_relative() => base.join(target),
          _ => target,
        });
      }
      continue;
    }
    if !SHELL_READ_COMMANDS.contains(&program) {
      continue;
    }
    for word in &words[1..] {
      if word.starts_with('-') {
        continue;
      }
      let Some(expanded) = expand_env(word) else { continue };
      let path = PathBuf::from(expanded);
      let resolved =
        if path.is_absolute() { Some(path) } else { cwd.as_ref().map(|base| base.join(&path)) };
      files.extend(resolved);
    }
  }
  files
}

/// The topics of the `charliebot memory query --topic <topic>` calls in a `Bash` command, skipping any call that also
/// names `--index`.
fn shell_memory_topics(command: &str) -> Vec<String> {
  let mut topics = Vec::new();
  for segment in split_segments(command) {
    let Some(words) = shlex::split(&segment) else { continue };
    let Some(query) = words.windows(2).position(|pair| pair[0] == "memory" && pair[1] == "query")
    else {
      continue;
    };
    if !words[..query]
      .iter()
      .any(|word| word == BINARY_NAME || word.ends_with(&format!("/{BINARY_NAME}")))
    {
      continue;
    }
    let arguments = &words[query + 2..];
    if arguments.iter().any(|word| word == "--index") {
      continue;
    }
    let mut iter = arguments.iter();
    while let Some(word) = iter.next() {
      if word == "--topic" {
        if let Some(topic) = iter.next() {
          topics.push(topic.clone());
        }
      } else if let Some(topic) = word.strip_prefix("--topic=") {
        topics.push(topic.to_string());
      }
    }
  }
  topics
}

/// The command split into its simple segments at `&&`, `||`, `;`, `|` and line breaks.
fn split_segments(command: &str) -> Vec<String> {
  command
    .replace("&&", "\n")
    .replace("||", "\n")
    .replace([';', '|'], "\n")
    .lines()
    .map(str::to_string)
    .collect()
}

/// `word` with `$NAME` and `${NAME}` replaced by the environment's values, or `None` when a name is unset: an operand
/// that names an unset variable names no known file.
fn expand_env(word: &str) -> Option<String> {
  let mut out = String::new();
  let mut rest = word;
  while let Some(index) = rest.find('$') {
    out.push_str(&rest[..index]);
    let after = &rest[index + 1..];
    let (name, remainder) = if let Some(braced) = after.strip_prefix('{') {
      let close = braced.find('}')?;
      (&braced[..close], &braced[close + 1..])
    } else {
      let end =
        after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
      (&after[..end], &after[end..])
    };
    if name.is_empty() {
      return None;
    }
    out.push_str(&std::env::var(name).ok()?);
    rest = remainder;
  }
  out.push_str(rest);
  Some(out)
}
