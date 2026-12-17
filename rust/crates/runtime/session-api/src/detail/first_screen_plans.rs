//! The plan registry a first-screen answer carries: the plans that the answer's rows link, under the wire cap.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use charliebot_compat::compression::gzip_level_one;
use charliebot_compat::file_urls::{FILE_SERVER_MOUNT, host_file, scan_link_targets};
use serde_json::{Value, json};

/// The gzip bytes above which the first-screen answer keeps fewer plans: `gzip_level_one` of the answer's JSON, the
/// measure the first-screen budget uses. Over the cap, the answer keeps the linked plans that fit.
pub(super) const PLAN_REGISTRY_WIRE_CAP_BYTES: usize = 2 * 1024;

/// The plan registry that one trim step's rows need: the plans whose version files the rows link, in the registry's
/// order.
///
/// `answer` is the plan answer the artifacts feature reads, `messages` the rows one trim step serves, and
/// `session_dir` the directory the version files sit under. A row links a plan when its text names one of the plan's
/// files, by a file-server link or by a bare absolute path. A plan no served row links is left out.
///
/// When every linked plan fits the cap, the answer keeps them all. Over the cap, it keeps plans in order of their
/// newest linking row, newest first, and the first plan that would take it over the cap ends the selection. The
/// answer keeps an empty `errors` list: the registry's errors name plans that did not project, and no row can link
/// one of them.
pub(super) fn first_screen_plan_registry(
  answer: &Value,
  messages: &[Value],
  session_dir: &Path,
) -> Value {
  let plans = answer["plans"].as_array().expect("the plan answer lists its plans");
  let linked = linked_plans(plans, messages, session_dir);
  let whole = selected_answer(plans, &linked);
  if wire_bytes(&whole) <= PLAN_REGISTRY_WIRE_CAP_BYTES {
    return whole;
  }
  let mut kept = Vec::new();
  for index in linked {
    kept.push(index);
    if wire_bytes(&selected_answer(plans, &kept)) > PLAN_REGISTRY_WIRE_CAP_BYTES {
      kept.pop();
      break;
    }
  }
  selected_answer(plans, &kept)
}

/// The gzip bytes of an answer: the measure the cap compares.
fn wire_bytes(answer: &Value) -> usize {
  gzip_level_one(&charliebot_compat::json::fast_json_bytes(answer)).len()
}

/// The answer that keeps the plans at `indexes`, in the registry's order.
fn selected_answer(plans: &[Value], indexes: &[usize]) -> Value {
  let mut indexes = indexes.to_vec();
  indexes.sort_unstable();
  let selected: Vec<Value> = indexes.iter().map(|index| plans[*index].clone()).collect();
  json!({"plans": selected, "errors": []})
}

/// The indexes of the plans the rows link, the plan of the newest linking row first. Plans that one row links keep the
/// registry's order.
fn linked_plans(plans: &[Value], messages: &[Value], session_dir: &Path) -> Vec<usize> {
  let mut plan_of_file: HashMap<PathBuf, usize> = HashMap::new();
  for (index, plan) in plans.iter().enumerate() {
    let files = plan["versions"]
      .as_array()
      .into_iter()
      .flatten()
      .filter_map(|version| version["file"].as_str());
    for file in files {
      plan_of_file.entry(session_dir.join(file)).or_insert(index);
    }
  }
  let mut newest_row: Vec<Option<usize>> = vec![None; plans.len()];
  for (row, message) in messages.iter().enumerate() {
    let Some(text) = message["content"].as_str() else { continue };
    for file in linked_files(text) {
      if let Some(index) = plan_of_file.get(&file) {
        newest_row[*index] = Some(row);
      }
    }
  }
  let mut linked: Vec<(usize, usize)> =
    newest_row.iter().enumerate().filter_map(|(index, row)| row.map(|row| (row, index))).collect();
  linked.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
  linked.into_iter().map(|(_, index)| index).collect()
}

/// The host files a row's text links: the URL and Markdown targets that name a file on this host, and the bare absolute
/// paths under the file-server mount. A target the URL splitter rejects names no file, so it links none.
fn linked_files(text: &str) -> Vec<PathBuf> {
  let mut files: Vec<PathBuf> = scan_link_targets(text)
    .iter()
    .filter_map(|link| host_file(Some(&link.target)).ok().flatten())
    .collect();
  files.extend(bare_mount_paths(text));
  files
}

/// The paths a bare file-server mount names in `text`: each mount followed by an absolute path, up to a character that
/// ends a path in prose or Markdown, without the sentence punctuation that closes it.
fn bare_mount_paths(text: &str) -> impl Iterator<Item = PathBuf> + '_ {
  text.match_indices(FILE_SERVER_MOUNT).filter_map(move |(start, _)| {
    let rest = &text[start + FILE_SERVER_MOUNT.len()..];
    rest.starts_with('/').then(|| {
      let end = rest
        .find(|character: char| character.is_whitespace() || "<>\"'`)]".contains(character))
        .unwrap_or(rest.len());
      PathBuf::from(rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '*']))
    })
  })
}
