//! Every skill and genre that the rule text names exists under skills/.
//!
//! The rules name a skill (`skill plan-approval`) or a genre (`skill writing-style, genre code`) at the step that needs
//! it. A renamed or removed one leaves the name loading nothing and the rule silently unread, so the test walks the
//! rule text and resolves each name.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

/// A named skill, with its genre when the text gives one. Only a hyphenated word counts as a name: prose puts plain
/// words after "skill", as in "a skill defines".
const REFERENCE: &str =
  r"\b[Ss]kill\s+(?P<name>[a-z0-9]+(?:-[a-z0-9]+)+)(?:,\s+genre\s+(?P<genre>[a-z]+(?:-[a-z]+)*))?";

/// Every file under `dir`, in no order yet.
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
  let mut entries: Vec<PathBuf> = fs::read_dir(dir)
    .unwrap_or_else(|error| panic!("read_dir {}: {error}", dir.display()))
    .map(|entry| entry.expect("dir entry").path())
    .collect();
  entries.sort();
  for path in entries {
    if path.is_dir() {
      collect_files(&path, out);
    } else {
      out.push(path);
    }
  }
}

#[test]
#[ignore = "integration"]
fn rule_text_skill_names_resolve() {
  let root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root");
  let skills = root.join("skills");
  let reference = Regex::new(REFERENCE).expect("the reference regex parses");
  let mut paths = Vec::new();
  for directory in ["prompts", "skills", "dev/improve"] {
    collect_files(&root.join(directory), &mut paths);
  }
  paths.retain(|path| path.extension().is_some_and(|ext| ext == "md" || ext == "html"));

  let mut genres_checked = 0;
  let mut broken = Vec::new();
  for path in paths {
    let text =
      fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    for capture in reference.captures_iter(&text) {
      let name = &capture["name"];
      let mut target = skills.join(name).join("SKILL.md");
      if let Some(genre) = capture.name("genre") {
        genres_checked += 1;
        target = skills.join(name).join("genres").join(format!("{}.md", genre.as_str()));
      }
      if !target.is_file() {
        broken.push(format!("{}: {}", path.display(), &capture[0]));
      }
    }
  }

  assert!(genres_checked > 0, "no genre reference found - the scan matched nothing");
  assert!(broken.is_empty(), "rule text names no such skill:\n  {}", broken.join("\n  "));
}
