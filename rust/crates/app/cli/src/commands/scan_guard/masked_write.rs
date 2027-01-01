//! Refuses a write that adds the mask text of a stored secret or a token shape (`charliebot_core::secret_mask`)
//! to an existing file. An agent reads `<masked: credentials.yaml section.key>` where the file holds the value, so
//! writing that view back replaces the value with the mask text.
//!
//! A write adds a mask text when its new content holds more occurrences of it than the content it replaces. Every loss
//! of a masked value raises that count, and a document that already quotes the mask text stays editable. The counted
//! texts are the mask texts of the values the profile masks now and of the token shapes. For the profile's own
//! `credentials.yaml`, every text of the mask's form counts, so a file that does not parse is guarded too.
//!
//! A shell command's output is masked after the command ends, so a command moves a mask text into a file only when its
//! own text holds it. Its write targets come from the `metadata_write` traversal.
//!
//! The credentials file is read only for a call whose input holds the mask's fixed prefix.

use std::cell::OnceCell;
use std::io::ErrorKind;
use std::path::Path;

use charliebot_agents::hook_commands::SCAN_GUARD_SUBCOMMAND;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::event_types;
use charliebot_core::paths::realpath;
use charliebot_core::secret_mask::{MASK_PREFIX, SecretMask, describe, mask_form_texts};
use serde_json::Value;

use super::metadata_write::{self, Roots, WriteRule, process_roots, resolve};
use crate::commands::{hook_io, secret_mask};

/// The refusal for a command the guard cannot read.
const UNREADABLE: &str = "scan-guard could not read this command well enough to check it for a write of a secret's mask text over a file";

const ADD_HEADER: &str = "*** Add File: ";
const UPDATE_HEADER: &str = "*** Update File: ";
const DELETE_HEADER: &str = "*** Delete File: ";
const MOVE_HEADER: &str = "*** Move to: ";

/// The refusal for a hook event that would add a mask text to an existing file, or `None`.
pub(super) fn refusal(event: &Value) -> Result<Option<String>, String> {
  let tool = event.get(event_types::TOOL_NAME).and_then(Value::as_str).unwrap_or("");
  let Some(input) = event.get(event_types::TOOL_INPUT) else {
    return Ok(None);
  };
  if !holds_prefix(input) {
    return Ok(None);
  }
  let guard = Guard { roots: process_roots()?, mask: OnceCell::new() };
  match tool {
    event_types::SHELL_TOOL | event_types::DEVIN_SHELL_TOOL => {
      let command = string(input, "command", tool)?;
      let judge = |path: &str, dir: Option<&str>, roots: &Roots| {
        let target = resolve(path, dir, roots)?;
        // Only a regular file that exists has a value to lose; `/dev/null` and a new path pass.
        if !Path::new(&target).is_file() {
          return None;
        }
        let entry = guard.added(&target, command, "")?;
        Some(format!(
          "scan-guard refuses this command: its text holds the mask of the {entry} and \
           it writes the existing file {target}. Tool output shows that mask in place of the stored value, so writing \
           it replaces the value with the mask text. Change only the other lines, with a small edit whose old and new \
           text leave the masked line out or an in-place command such as `sed -i` that holds no mask text. When the \
           mask is text you mean to quote elsewhere, run the writes to existing files in a command of their own."
        ))
      };
      metadata_write::refusal_with(
        event,
        &WriteRule { judge: &judge, probe: None, unreadable: UNREADABLE, for_loops: false },
      )
    }
    event_types::APPLY_PATCH_TOOL => {
      let cwd = hook_io::event_cwd(event)?;
      guard.patch(string(input, "command", tool)?, cwd.as_deref())
    }
    event_types::WRITE_TOOL
    | event_types::DEVIN_WRITE_TOOL
    | event_types::EDIT_TOOL
    | event_types::DEVIN_EDIT_TOOL
    | event_types::MULTI_EDIT_TOOL
    | event_types::NOTEBOOK_EDIT_TOOL => guard.file_tool(event, tool, input),
    _ => Ok(None),
  }
}

/// Whether a string of `value` holds the mask's fixed prefix.
fn holds_prefix(value: &Value) -> bool {
  match value {
    Value::String(text) => text.contains(MASK_PREFIX),
    Value::Array(items) => items.iter().any(holds_prefix),
    Value::Object(map) => map.values().any(holds_prefix),
    _ => false,
  }
}

fn string<'a>(input: &'a Value, field: &str, tool: &str) -> Result<&'a str, String> {
  input
    .get(field)
    .and_then(Value::as_str)
    .ok_or_else(|| format!("{tool} hook input must include a string tool_input.{field}"))
}

/// The text of the file at `path`, or `None` when no file is there.
fn current_text(path: &str) -> Result<Option<String>, String> {
  match std::fs::read(path) {
    Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
      Ok(None)
    }
    Err(error) => Err(format!("scan-guard cannot read {path} to check this write: {error}")),
  }
}

/// The source of the notebook cell that `cell_id` names, by its id or as `cell-<index>`; empty when no cell matches.
fn cell_source(notebook: &str, cell_id: &str) -> String {
  let notebook: Value = serde_json::from_str(notebook).unwrap_or_default();
  let Some(cells) = notebook.get("cells").and_then(Value::as_array) else {
    return String::new();
  };
  let cell = cells
    .iter()
    .find(|cell| cell.get("id").and_then(Value::as_str) == Some(cell_id))
    .or_else(|| cells.get(cell_id.strip_prefix("cell-")?.parse::<usize>().ok()?));
  match cell.and_then(|cell| cell.get("source")) {
    Some(Value::String(source)) => source.clone(),
    Some(Value::Array(lines)) => lines.iter().filter_map(Value::as_str).collect(),
    _ => String::new(),
  }
}

/// The check of one hook call: the profile's roots, and its mask once a target needs it.
struct Guard {
  roots: Roots,
  mask: OnceCell<SecretMask>,
}

impl Guard {
  /// The description of a counted mask text that `new` holds more of than `old`, for a write to the absolute path
  /// `target`.
  fn added(&self, target: &str, new: &str, old: &str) -> Option<String> {
    let adds = |mask: &&str| new.matches(*mask).count() > old.matches(*mask).count();
    let target = Path::new(target);
    let load = || secret_mask::load_or_report(SCAN_GUARD_SUBCOMMAND, &self.roots.store);
    let mask = if realpath(target) == realpath(&self.roots.store.join(CREDENTIALS_FILENAME))
      || self.mask.get_or_init(load).lists(target)
    {
      mask_form_texts(new).find(adds)
    } else {
      self.mask.get_or_init(load).mask_texts().find(adds)
    }?;
    Some(describe(mask))
  }

  /// The refusal for a file tool or a patch that adds a mask text to the file at `target`, or `None`.
  fn refused(&self, target: &str, new: &str, old: &str) -> Option<String> {
    let entry = self.added(target, new, old)?;
    Some(format!(
      "scan-guard refuses this write: it adds the mask of the {entry} to {target}. Tool \
       output shows that mask in place of the stored value, so writing it replaces the value with the mask text. Keep \
       the line that holds the value out of your change: edit only the lines around it with a small edit whose old and \
       new text leave that line out, or run a shell command that changes the other lines in place, such as `sed -i`, \
       and holds no mask text."
    ))
  }

  /// The refusal for a whole-file write or an edit by a Claude Code or Devin file tool.
  fn file_tool(&self, event: &Value, tool: &str, input: &Value) -> Result<Option<String>, String> {
    let field = if tool == event_types::NOTEBOOK_EDIT_TOOL {
      event_types::TOOL_INPUT_NOTEBOOK_PATH
    } else {
      event_types::TOOL_INPUT_FILE_PATH
    };
    let path = string(input, field, tool)?;
    let cwd = hook_io::event_cwd(event)?;
    let target = hook_io::absolute_file_path(path, cwd.as_deref())
      .ok_or_else(|| format!("{tool} hook input names a relative path and no cwd"))?;
    let Some(current) = current_text(&target)? else {
      return Ok(None);
    };
    match tool {
      event_types::WRITE_TOOL | event_types::DEVIN_WRITE_TOOL => {
        Ok(self.refused(&target, string(input, "content", tool)?, &current))
      }
      event_types::NOTEBOOK_EDIT_TOOL => {
        let old = match input.get("edit_mode").and_then(Value::as_str) {
          Some("delete") => return Ok(None),
          Some("insert") => String::new(),
          _ => cell_source(&current, input.get("cell_id").and_then(Value::as_str).unwrap_or("")),
        };
        Ok(self.refused(&target, string(input, "new_source", tool)?, &old))
      }
      _ => {
        let edits = if tool == event_types::MULTI_EDIT_TOOL {
          input
            .get("edits")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{tool} hook input must include an array tool_input.edits"))?
            .iter()
            .collect()
        } else {
          vec![input]
        };
        for edit in edits {
          let new = string(edit, "new_string", tool)?;
          if let Some(reason) = self.refused(&target, new, string(edit, "old_string", tool)?) {
            return Ok(Some(reason));
          }
        }
        Ok(None)
      }
    }
  }

  /// The refusal for an `apply_patch` body. An added file replaces the whole current one; an update replaces its `-`
  /// lines with its `+` lines; a move also replaces the destination with the source.
  fn patch(&self, patch: &str, cwd: Option<&str>) -> Result<Option<String>, String> {
    let mut sections: Vec<PatchSection<'_>> = Vec::new();
    for line in patch.lines() {
      if let Some(path) = line.strip_prefix(ADD_HEADER) {
        sections.push(PatchSection::new(path, true));
      } else if let Some(path) = line.strip_prefix(UPDATE_HEADER) {
        sections.push(PatchSection::new(path, false));
      } else if line.starts_with(DELETE_HEADER) {
        continue;
      } else if let Some(section) = sections.last_mut() {
        if let Some(path) = line.strip_prefix(MOVE_HEADER) {
          section.move_to = Some(path);
        } else if let Some(added) = line.strip_prefix('+') {
          section.added.extend([added, "\n"]);
        } else if let Some(removed) = line.strip_prefix('-') {
          section.removed.extend([removed, "\n"]);
        }
      }
    }
    for section in sections {
      let absolute = |path: &str| {
        hook_io::absolute_file_path(path, cwd)
          .ok_or_else(|| "apply_patch names a relative path and no cwd".to_string())
      };
      let source = absolute(section.path)?;
      let target = match section.move_to {
        Some(path) => absolute(path)?,
        None => source.clone(),
      };
      let Some(current) = current_text(&target)? else {
        continue;
      };
      let (mut new, mut old) = (section.added, section.removed);
      if section.adds_file {
        old = current;
      } else if target != source {
        new.push_str(&current_text(&source)?.unwrap_or_default());
        old.push_str(&current);
      }
      if let Some(reason) = self.refused(&target, &new, &old) {
        return Ok(Some(reason));
      }
    }
    Ok(None)
  }
}

/// One file's part of a patch.
struct PatchSection<'a> {
  path: &'a str,
  move_to: Option<&'a str>,
  adds_file: bool,
  added: String,
  removed: String,
}

impl<'a> PatchSection<'a> {
  fn new(path: &'a str, adds_file: bool) -> Self {
    Self { path, move_to: None, adds_file, added: String::new(), removed: String::new() }
  }
}
