//! The delegate preflight for task specs that mention an origin-reading entry while banning the worker push,
//! and the config section that names those entries.

use charliebot_core::config::{CharlieBotConfig, ConfigSection, SectionModel};
use charliebot_core::text_repr::str_repr;
use serde::{Deserialize, Deserializer, Serialize};

/// The registered config section holding delegation preflight settings.
pub const CONFIG_SECTION: &str = "delegate";
/// The dotted key `charliebot config get` reads for the entry list.
pub const ORIGIN_READING_ENTRIES_KEY: &str = "delegate.origin_reading_entries";

/// The `delegate:` config section. An omitted section leaves the preflight off.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DelegateConfig {
  /// Command texts that read the worker's task branch from origin. An empty list turns the preflight off.
  #[serde(default, deserialize_with = "non_empty_entries")]
  pub origin_reading_entries: Vec<String>,
}

fn non_empty_entries<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
  D: Deserializer<'de>,
{
  let entries = Vec::<String>::deserialize(deserializer)?;
  if entries.iter().any(|entry| entry.trim().is_empty()) {
    return Err(serde::de::Error::custom("entries must be non-empty strings"));
  }
  Ok(entries)
}

impl SectionModel for DelegateConfig {
  const KEY: &'static str = CONFIG_SECTION;
}

/// The registered `delegate:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<DelegateConfig>(&[])
}

/// Refuse a task spec that both mentions a configured origin-reading entry and bans the worker push.
pub fn check_origin_reading_push_ban(
  task_spec: &str,
  cfg: &CharlieBotConfig,
) -> Result<(), String> {
  let entries = &cfg.section::<DelegateConfig>(CONFIG_SECTION).origin_reading_entries;
  check_entries(task_spec, entries)
}

fn check_entries(task_spec: &str, entries: &[String]) -> Result<(), String> {
  let mentioned: Vec<&str> = entries
    .iter()
    .filter(|entry| task_spec.contains(entry.as_str()))
    .map(|entry| entry.as_str())
    .collect();
  if mentioned.is_empty() {
    return Ok(());
  }
  let Some(sentence) = prohibition_sentence(task_spec) else {
    return Ok(());
  };
  let mentioned = mentioned.iter().map(|entry| str_repr(entry)).collect::<Vec<_>>().join(", ");
  Err(format!(
    "task spec refused by the origin-reading-entry check: it mentions {mentioned} from config key \
     {ORIGIN_READING_ENTRIES_KEY} and forbids the worker push in {}; remove the prohibition sentence from the task \
     spec. The worker push rule is the workflow_origin_push section of prompts/worker.md.",
    str_repr(sentence)
  ))
}

/// The prohibition spellings the preflight recognizes. The check is lexical, not a classifier: it covers the common
/// direct forms and leaves other wording outside it.
const PUSH_PROHIBITIONS: &[&str] = &[
  "no push",
  "no pushing",
  "do not push",
  "don't push",
  "do not git push",
  "never push",
  "must not push",
  "may not push",
  "cannot push",
  "can't push",
  "not allowed to push",
  "forbidden to push",
  "without pushing",
  "pushing is forbidden",
  "不推送",
  "禁止推送",
  "不得推送",
  "不可推送",
  "不准推送",
  "不要推送",
  "不应推送",
  "不能推送",
  "勿推送",
  "不 push",
  "禁止 push",
  "不得 push",
  "不可 push",
  "不准 push",
  "不要 push",
  "不应 push",
  "不能 push",
  "勿 push",
];

// These complete sentences restrict other branches while leaving the worker's task branch publishable.
const OTHER_BRANCH_RESTRICTIONS: &[&str] = &[
  "do not push other branches",
  "don't push other branches",
  "no pushing other branches",
  "no push to other branches",
  "不要推送其他分支",
  "不推送其他分支",
  "禁止推送其他分支",
  "不 push 其他分支",
];

fn prohibition_sentence(task_spec: &str) -> Option<&str> {
  task_spec
    .lines()
    .flat_map(sentence_segments)
    .find(|segment| is_push_prohibition(segment))
    .map(str::trim)
}

fn is_push_prohibition(text: &str) -> bool {
  let lowercase = text.to_lowercase();
  let sentence = lowercase
    .trim()
    .trim_start_matches(['-', '*', ' '])
    .trim_end_matches(['.', '!', '?', '。', '！', '？'])
    .trim();
  if OTHER_BRANCH_RESTRICTIONS.contains(&sentence) {
    return false;
  }
  PUSH_PROHIBITIONS.iter().any(|phrase| lowercase.contains(phrase))
}

fn sentence_segments(line: &str) -> Vec<&str> {
  let mut segments = Vec::new();
  let mut start = 0;
  for (index, character) in line.char_indices() {
    if matches!(character, '.' | '!' | '?' | '。' | '！' | '？') {
      let end = index + character.len_utf8();
      segments.push(&line[start..end]);
      start = end;
    }
  }
  if start < line.len() {
    segments.push(&line[start..]);
  }
  segments
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_core::config::{CONFIG_FILENAME, ConfigSchema, load_config};

  fn entries(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_string()).collect()
  }

  fn load_delegate(yaml: &str) -> Result<DelegateConfig, String> {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join(CONFIG_FILENAME), yaml).expect("write the config");
    let schema = ConfigSchema { sections: vec![section()], ..ConfigSchema::default() };
    let cfg = load_config(home.path(), &schema).map_err(|error| error.to_string())?;
    Ok(cfg.section::<DelegateConfig>(CONFIG_SECTION).clone())
  }

  #[test]
  fn the_entry_list_defaults_empty_parses_and_validates_entries() {
    assert!(load_delegate("").expect("an omitted section loads").origin_reading_entries.is_empty());
    let parsed = load_delegate(
      "delegate:\n  origin_reading_entries:\n    - queue submit\n    - record review\n",
    )
    .expect("the entry list parses");
    assert_eq!(parsed.origin_reading_entries, entries(&["queue submit", "record review"]));

    for (yaml, needle) in [
      ("delegate:\n  origin_reading_entries: queue submit\n", "expected a sequence"),
      ("delegate:\n  origin_reading_entries: ['']\n", "entries must be non-empty strings"),
      ("delegate:\n  unknown: true\n", "unknown field"),
    ] {
      let error = load_delegate(yaml).expect_err("invalid delegate config is refused");
      assert!(error.contains("delegate") && error.contains(needle), "{error}");
    }
  }

  #[test]
  fn a_spec_with_an_entry_and_a_prohibition_is_refused_with_both_texts() {
    let spec = "Submit through `run_tool.sh queue submit`. Do not change any repository content and do not push.\n";
    let error = check_entries(spec, &entries(&["queue submit"])).expect_err("the spec is refused");
    assert!(error.contains("'queue submit'"), "{error}");
    assert!(error.contains("'Do not change any repository content and do not push.'"), "{error}");
    assert!(!error.contains("Submit through"), "{error}");
    assert!(error.contains(ORIGIN_READING_ENTRIES_KEY), "{error}");
    assert!(error.contains("remove the prohibition sentence"), "{error}");
    assert!(error.contains("workflow_origin_push"), "{error}");
  }

  #[test]
  fn a_spec_without_the_entry_or_the_prohibition_passes() {
    let entry_spec = "Submit through `run_tool.sh queue submit` and report the job.";
    check_entries(entry_spec, &entries(&["queue submit"]))
      .expect("an entry without a prohibition passes");
    let prohibition_spec = "Do not push the branch. Submit through `run_tool.sh queue submit`.";
    check_entries(prohibition_spec, &entries(&["other entry"]))
      .expect("a prohibition without the entry passes");
    check_entries(prohibition_spec, &[]).expect("an empty configuration turns the check off");
  }

  #[test]
  fn the_prohibition_reading_is_case_insensitive_and_covers_chinese() {
    for sentence in [
      "No push.",
      "Do NOT push the branch.",
      "任务分支不推送。",
      "禁止推送任务分支。",
      "任务分支不 push。",
    ] {
      let spec = format!("Submit through queue submit. {sentence}");
      let error = check_entries(&spec, &entries(&["queue submit"]))
        .expect_err("the prohibition is recognized");
      assert!(error.contains("workflow_origin_push"), "{error}");
    }
  }

  #[test]
  fn restricting_other_branches_does_not_ban_the_task_branch() {
    for restriction in ["Do not push other branches.", "- 不要推送其他分支。"] {
      let spec = format!("Submit through queue submit. {restriction}");
      check_entries(&spec, &entries(&["queue submit"]))
        .expect("the task branch may still be pushed");
    }
    let spec = "Submit through queue submit. Do not push other branches or the task branch.";
    assert!(check_entries(spec, &entries(&["queue submit"])).is_err());
  }
}
