//! The task text of the daily repeated-requirements judge call (`charliebot taste repeat-input`): every text that
//! already records the user's wishes as it stood when the window opened, then the user's messages of the window.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::home::{MEMORY_DIR_NAME, MEMORY_ENTRIES_DIR_NAME, SKILLS_DIR_NAME};
use charliebot_core::{config, git};
use charliebot_tasks::prompts::PROMPTS_DIR_NAME;
use regex::Regex;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};

use crate::candidates::{self, Candidate, CandidateSource};
use crate::store::{self, SourceRef};

/// The skills whose text holds the user's wishes about how agents work and write.
const RULE_SKILLS: [&str; 6] =
  ["writing-style", "plan-approval", "file-server", "feishu", "slack", "project"];
/// How long before the window a choice row is still listed.
const ROW_DAYS: i64 = 90;
/// A paragraph of this many characters or fewer states no wish.
const PARAGRAPH_MIN: usize = 40;
const PARAGRAPH_MAX: usize = 700;

/// The whole text for the window `[since, until)`: rules and memory entries, recorded choices, and messages.
pub fn render<F>(
  home: &Path,
  repo: &Path,
  since: OffsetDateTime,
  until: OffsetDateTime,
  read_plans: &F,
) -> anyhow::Result<String>
where
  F: Fn(&Path) -> anyhow::Result<Option<Vec<Value>>>,
{
  let before = since.format(&Rfc3339).context("format the window's start")?;
  let sources =
    [CandidateSource::Comments, CandidateSource::DownvoteReplies, CandidateSource::Chat].into();
  let mut messages = Vec::new();
  for candidate in candidates::collect(&config::sessions_dir_in(home), since, &sources, read_plans)?
  {
    let moment = OffsetDateTime::parse(&candidate.timestamp, &Rfc3339)
      .with_context(|| format!("a candidate timestamp {:?}", candidate.timestamp))?;
    if moment < until {
      messages.push((moment, candidate));
    }
  }

  let mut files = rule_files(repo, &before)?;
  files.extend(memory_files(&home.join(MEMORY_DIR_NAME), &before)?);
  let records = record_lines(&files).join("\n");
  let window_events: BTreeSet<&str> =
    messages.iter().filter_map(|(_, message)| event_id(message)).collect();
  let rows = row_lines(home, since, &window_events)?.join("\n");
  let day = message_blocks(&messages)?.join("\n");
  Ok(format!(
    "# Rules and memory entries\n\n{records}\n\n# Recorded choices of the user (chosen | reason)\n\n{rows}\n\n\
     # Messages of the day\n\n{day}"
  ))
}

fn git_stdout(repo: &Path, args: &[&str]) -> anyhow::Result<String> {
  let output = git::command_in(repo).args(args).output().context("run git")?;
  if !output.status.success() {
    bail!(
      "git -C {} {}: {}",
      repo.display(),
      args.join(" "),
      String::from_utf8_lossy(&output.stderr).trim()
    );
  }
  Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The `.md` files under `roots` at the last first-parent commit of `reference` before `before`, in tree order.
fn files_at(
  repo: &Path,
  reference: &str,
  before: &str,
  roots: &[&str],
  keep: impl Fn(&str) -> bool,
) -> anyhow::Result<Vec<(String, String)>> {
  let commit = git_stdout(
    repo,
    &["rev-list", "-1", "--first-parent", &format!("--before={before}"), reference],
  )?;
  let commit = commit.trim();
  if commit.is_empty() {
    bail!("{}: {reference} has no commit before {before}", repo.display());
  }
  let mut args = vec!["ls-tree", "-r", "-z", "--name-only", commit, "--"];
  args.extend(roots);
  let mut files = Vec::new();
  for path in git_stdout(repo, &args)?.split('\0') {
    if path.ends_with(".md") && keep(path) {
      files.push((path.to_string(), git_stdout(repo, &["show", &format!("{commit}:{path}")])?));
    }
  }
  Ok(files)
}

fn rule_files(repo: &Path, before: &str) -> anyhow::Result<Vec<(String, String)>> {
  let origin_main = git::remote_ref("main");
  let has_origin_main =
    git::command_in(repo).args(["rev-parse", "--verify", "--quiet", &origin_main]).output()?;
  let reference = if has_origin_main.status.success() { origin_main.as_str() } else { "HEAD" };
  files_at(repo, reference, before, &[PROMPTS_DIR_NAME, SKILLS_DIR_NAME], |path| {
    match path.strip_prefix(SKILLS_DIR_NAME).and_then(|rest| rest.strip_prefix('/')) {
      Some(rest) => rest.split('/').next().is_some_and(|skill| RULE_SKILLS.contains(&skill)),
      None => !Path::new(path).starts_with(Path::new(PROMPTS_DIR_NAME).join("cron")),
    }
  })
}

/// The memory entries, named `memory/entries/…`. A memory store under git is read as it stood at `before`; a plain
/// directory has no history and is read as it is.
fn memory_files(memory: &Path, before: &str) -> anyhow::Result<Vec<(String, String)>> {
  let files = if memory.join(git::GIT_DIR_NAME).exists() {
    files_at(memory, "HEAD", before, &[MEMORY_ENTRIES_DIR_NAME], |_| true)?
  } else {
    let mut paths = Vec::new();
    markdown_paths(&memory.join(MEMORY_ENTRIES_DIR_NAME), &mut paths)?;
    paths.sort();
    paths
      .into_iter()
      .map(|path| {
        let text =
          std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let name = path.strip_prefix(memory).context("a memory entry outside the store")?;
        Ok((name.display().to_string(), text))
      })
      .collect::<anyhow::Result<_>>()?
  };
  Ok(files.into_iter().map(|(path, text)| (format!("{MEMORY_DIR_NAME}/{path}"), text)).collect())
}

fn markdown_paths(dir: &Path, paths: &mut Vec<PathBuf>) -> anyhow::Result<()> {
  if !dir.is_dir() {
    return Ok(());
  }
  for entry in std::fs::read_dir(dir).with_context(|| format!("list {}", dir.display()))? {
    let path = entry?.path();
    if path.is_dir() {
      markdown_paths(&path, paths)?;
    } else if path.extension().is_some_and(|extension| extension == "md") {
      paths.push(path);
    }
  }
  Ok(())
}

/// Each file under a `## <path>` heading, one `- R<n>:` (memory: `- M<n>:`) line for each paragraph.
fn record_lines(files: &[(String, String)]) -> Vec<String> {
  // A paragraph ends at a line break that a list item, a blank line, a heading or a numbered item follows.
  let boundary = Regex::new(r"\n(?:\s*[-*] |\n|#|\d+\. )").expect("the paragraph pattern compiles");
  let mut lines = Vec::new();
  let mut number = 0;
  for (path, text) in files {
    let mut starts = vec![0];
    let mut from = 0;
    while let Some(found) = boundary.find_at(text, from) {
      starts.push(found.start() + 1);
      from = found.start() + 1;
    }
    starts.push(text.len() + 1);
    let prefix = if Path::new(path).starts_with(MEMORY_DIR_NAME) { 'M' } else { 'R' };
    let mut heading = false;
    for pair in starts.windows(2) {
      let paragraph = collapse(&text[pair[0].min(text.len())..(pair[1] - 1).min(text.len())]);
      if paragraph.chars().count() <= PARAGRAPH_MIN {
        continue;
      }
      if !heading {
        lines.push(format!("## {path}"));
        heading = true;
      }
      lines.push(format!("- {prefix}{number}: {}", head(&paragraph, PARAGRAPH_MAX)));
      number += 1;
    }
  }
  lines
}

/// The rows decided in the `ROW_DAYS` before the window, without the rows that a message of the window produced.
fn row_lines(
  home: &Path,
  since: OffsetDateTime,
  window_events: &BTreeSet<&str>,
) -> anyhow::Result<Vec<String>> {
  let store = store::load_store(&store::taste_dir(home))?;
  let oldest = since - Duration::days(ROW_DAYS);
  let mut lines = Vec::new();
  for row in store.rows() {
    let decided = OffsetDateTime::parse(&row.decided_at, &Rfc3339)
      .with_context(|| format!("row {}: decided_at {:?}", row.id, row.decided_at))?;
    let in_window_event = matches!(&row.source.reference, SourceRef::Event(event) if window_events.contains(event.as_str()));
    if decided < oldest || decided >= since || in_window_event {
      continue;
    }
    let text =
      collapse(&format!("{} | reason: {}", head(&row.chosen, 220), head(&row.reason, 160)));
    lines.push(format!("- {}: {}", row.id, head(&text, 190)));
  }
  Ok(lines)
}

fn event_id(candidate: &Candidate) -> Option<&str> {
  match &candidate.reference {
    SourceRef::Event(event) => Some(event),
    SourceRef::PlanVersion(_) => None,
  }
}

/// One block for each message. Its id is the event id's first 8 characters, or the whole id where two messages of
/// the window share those.
fn message_blocks(messages: &[(OffsetDateTime, Candidate)]) -> anyhow::Result<Vec<String>> {
  let mut prefixes: BTreeMap<String, usize> = BTreeMap::new();
  for (_, message) in messages {
    if let Some(event) = event_id(message) {
      *prefixes.entry(head(event, 8)).or_default() += 1;
    }
  }
  let link = Regex::new(r"https?://\S+").expect("the link pattern compiles");
  let mut blocks = Vec::new();
  for (moment, message) in messages {
    let Some(event) = event_id(message) else { continue };
    let Some(text) = message_text(&message.text) else { continue };
    let prefix = head(event, 8);
    let id = if prefixes[&prefix] > 1 { event } else { &prefix };
    let moment = moment.to_offset(UtcOffset::UTC);
    let previous = collapse(message.previous_web_reply.as_deref().unwrap_or_default());
    let previous = link.replace_all(&previous, "[link]");
    let previous = if previous.is_empty() {
      String::new()
    } else {
      let skip = previous.chars().count().saturating_sub(250);
      format!("the agent had just written: …{}\n", previous.chars().skip(skip).collect::<String>())
    };
    blocks.push(format!(
      "### {id} · session {} · {:02}-{:02}T{:02}:{:02}\n{previous}user: {text}\n",
      head(&message.session_id, 8),
      u8::from(moment.month()),
      moment.day(),
      moment.hour(),
      moment.minute(),
    ));
  }
  Ok(blocks)
}

/// The user's own words of one message. A comment batch (`▸` quoted text, `↳` answer) gives one unit for each
/// answered comment, joined by ` // `. `None` when every answer is a bare button word.
fn message_text(text: &str) -> Option<String> {
  if !text.contains('↳') {
    return Some(head(&collapse(text), 1200));
  }
  let item = Regex::new(r"\n\s*\d+\. ▸").expect("the item pattern compiles");
  let answer_end = Regex::new(r"\n\s*(?:↳|\d+\. ▸)").expect("the answer pattern compiles");
  let quote_end = Regex::new(r"\n\s*↳").expect("the quote pattern compiles");
  let waiting =
    Regex::new(r"Waiting on you · session \S+ · (?:item|whol\w*) \S* ?(?:· since \S+)?")
      .expect("the waiting pattern compiles");
  let mut starts = vec![0];
  starts.extend(item.find_iter(text).map(|found| found.start() + 1));
  starts.push(text.len());
  let mut units = Vec::new();
  for pair in starts.windows(2) {
    let segment = &text[pair[0]..pair[1]];
    let Some((_, quoted)) = segment.split_once('▸') else { continue };
    let Some(quote) = quote_end.find(quoted).map(|end| &quoted[..end.start()]) else { continue };
    let mut answers = Vec::new();
    let mut rest = segment;
    while let Some((_, after)) = rest.split_once('↳') {
      let end = answer_end.find(after).map_or(after.len(), |found| found.start());
      let answer = collapse(&after[..end]);
      if !answer.is_empty() && answer != "Reply" {
        answers.push(answer);
      }
      rest = &after[end..];
    }
    let answer = answers.join(" ");
    if answer.is_empty() || answer == "Done" {
      continue;
    }
    let context = collapse(quote);
    let context = waiting.replace_all(&context, "Waiting on you item");
    units.push(format!("[on: {}] {}", head(&context, 110), head(&answer, 1200)));
  }
  if units.is_empty() { None } else { Some(units.join(" // ")) }
}

fn collapse(text: &str) -> String {
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn head(text: &str, characters: usize) -> String {
  text.chars().take(characters).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_comment_batch_gives_one_unit_for_each_answer_in_its_own_words() {
    let batch = "[Artifact comments · /p.html] (3)\n\n1. ▸ Which store?\n↳ keep the file\n↳ Reply\n\
                 2. ▸ Ship it?\n↳ Done\n3. ▸ Waiting on you · session ab12 · item 4 · since 10-01\n  ↳ 用中文写";
    assert_eq!(
      message_text(batch).expect("two answers remain"),
      "[on: Which store?] keep the file // [on: Waiting on you item] 用中文写"
    );
    assert_eq!(message_text("▸ Ship it?\n↳ Done"), None);
    assert_eq!(message_text("plain\n  words").as_deref(), Some("plain words"));
  }
}
