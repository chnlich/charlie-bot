//! The catalog of the sources an on-demand context can deliver, scanned fresh for each turn from four categories: the
//! repository documents under the workspace directories, the repository-private skills, the non-resident master memory
//! entries, and the global synced skills. The scan names each item by a key that the marker and the unread list reuse.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::home::{CLAUDE_CONFIG_DIR_NAME, SKILL_FILE_NAME};
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::backend::{AGENTS_INSTRUCTIONS_FILE_NAME, CLAUDE_INSTRUCTIONS_FILE_NAME};
use charliebot_services::memory_hooks::{MemoryEntryView, memory_ref};
use serde::Deserialize;

use super::ownership::Ownership;
use super::triggers::{ranking_tokens, skill_triggers};

pub const MODEL_TEXT: &str = "skill:writing-style/model-text";

/// The repository documents that the scan reads, in the order a repository lists them.
const REPO_DOC_NAMES: [&str; 2] = [CLAUDE_INSTRUCTIONS_FILE_NAME, AGENTS_INSTRUCTIONS_FILE_NAME];
/// The config directories of a repository; the `skills` directory under each one holds its private skills.
const REPO_SKILL_DIRS: [&str; 2] = [CLAUDE_CONFIG_DIR_NAME, ".agents"];
/// The directory under the charlie-bot checkout and the profile home that holds the synced global skills.
const SKILLS_DIR_NAME: &str = "skills";
/// The audience that admits a memory entry to the manager.
const MASTER_AUDIENCE: &str = "master";
/// A repository document at most this many bytes is a redirect stub, which names another file and carries no content.
pub const REDIRECT_STUB_MAX_BYTES: usize = 160;

/// The source category of a catalog item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
  /// `CLAUDE.md` or `AGENTS.md` of a repository under a workspace directory.
  RepoDoc,
  /// A skill in a repository's `.claude/skills` or `.agents/skills`.
  RepoSkill,
  /// A skill in the charlie-bot checkout or the profile home.
  GlobalSkill,
  /// A non-resident memory entry with the master audience.
  Memory,
}

/// One source that the on-demand context can deliver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
  /// `repo:<repo>/<file>`, `skill:<name>`, `skill:<repo>/<name>` or `memory:<topic>/<slug>`.
  pub key: String,
  /// The category of the item.
  pub kind: Kind,
  /// A short title of the item: its first heading, its description or its entry title.
  pub title: String,
  /// The canonical path of a document or a skill file; `None` for a memory entry.
  pub path: Option<PathBuf>,
  /// The owning repository's directory name, for a repository document or a repository-private skill.
  pub repo: Option<String>,
  /// The skill name, for a skill.
  pub skill: Option<String>,
  /// The topic, for a memory entry.
  pub topic: Option<String>,
  /// The item's text: a file's content, or a memory entry's body. The renderer inlines or outlines it.
  pub text: String,
  /// The item's size in bytes, which is the length of `text`.
  pub bytes: usize,
  /// The words that name the item on their own: a memory entry's or a skill's full slug, and the entities its title or
  /// description names. A turn that names one of them matches the item even when it names no topic, repository or skill.
  pub match_triggers: BTreeSet<String>,
  /// The words that rank the item within its topic: the non-stopword words of its slug and title. A topic's entries
  /// rank by how many of these the turn names, and they never match a turn by themselves.
  pub ranking_tokens: BTreeSet<String>,
}

/// The scanned catalog of one turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
  /// Every item, in category order: repository documents, memory entries, repository skills, global skills.
  pub items: Vec<Item>,
  /// The directory names of the repositories under the workspace directories, and of the charlie-bot checkout.
  pub repos: BTreeSet<String>,
  /// The directory name of the charlie-bot checkout, which the path `rust/crates/` also names.
  pub self_repo: Option<String>,
  /// The topics of the non-resident memory entries that the scan kept.
  pub topics: BTreeSet<String>,
}

/// The directories and the file trees that one scan reads.
pub struct Roots<'a> {
  /// The workspace directories; each holds repositories one level below it.
  pub workspace_dirs: &'a [PathBuf],
  /// The charlie-bot checkout: its directory name names the self repository, and its served `skills` root holds global
  /// skills.
  pub charlie_bot: &'a RepoRoot,
  /// The profile home, whose `skills` directory holds the user's global skills.
  pub charliebot_home: &'a Path,
}

/// The fields of a skill's header that the matcher reads.
#[derive(Deserialize, Default)]
pub(super) struct SkillHeader {
  #[serde(default)]
  description: String,
}

/// Scan the four categories. A workspace directory that is missing fails the scan, because the operator configured
/// it; an optional file that does not exist is skipped.
pub fn scan(roots: &Roots<'_>, memory: &[MemoryEntryView]) -> anyhow::Result<Catalog> {
  let mut catalog = Catalog::default();
  let mut seen = BTreeSet::new();
  let mut repo_docs = Vec::new();
  let mut repo_skills = Vec::new();
  for workspace in roots.workspace_dirs {
    if !workspace.is_dir() {
      anyhow::bail!("workspace directory {} is missing or is not a directory", workspace.display());
    }
    for repo_dir in child_dirs(workspace)? {
      let repo = file_name(&repo_dir)?;
      catalog.repos.insert(repo.clone());
      for doc in REPO_DOC_NAMES {
        repo_docs.push((repo.clone(), repo_dir.join(doc)));
      }
      for skill_dir in REPO_SKILL_DIRS {
        for skill in skill_dirs(&repo_dir.join(skill_dir).join(SKILLS_DIR_NAME))? {
          repo_skills.push((repo.clone(), skill));
        }
      }
    }
  }
  if let Some(name) = roots.charlie_bot.path().file_name().and_then(|name| name.to_str()) {
    catalog.repos.insert(name.to_string());
    catalog.self_repo = Some(name.to_string());
  }

  let mut global_skills = Vec::new();
  let charlie_bot_skills = roots.charlie_bot.served_root(SKILLS_DIR_NAME).join(SKILLS_DIR_NAME);
  for root in [charlie_bot_skills, roots.charliebot_home.join(SKILLS_DIR_NAME)] {
    global_skills.extend(skill_dirs(&root)?);
  }

  // The repository documents come first, then the memory entries, then the skills. Each file joins once, under the
  // first category that reaches it, so a symlink to a file already seen is not listed again.
  for (repo, path) in repo_docs {
    if let Some(item) = repo_doc_item(&repo, &path, &mut seen)? {
      catalog.items.push(item);
    }
  }
  let master_memory: Vec<&MemoryEntryView> = memory
    .iter()
    .filter(|view| {
      !view.is_resident && view.audience.iter().any(|audience| audience == MASTER_AUDIENCE)
    })
    .collect();
  catalog.topics = master_memory.iter().map(|view| view.topic.clone()).collect();
  let slugs: Vec<&str> = master_memory.iter().map(|view| view.slug.as_str()).collect();
  let skill_names: Vec<&str> = global_skills
    .iter()
    .chain(repo_skills.iter().map(|(_, skill)| skill))
    .map(|skill| skill.name.as_str())
    .collect();
  let ownership = Ownership::new(&catalog.repos, &catalog.topics, &skill_names, &slugs);
  for view in master_memory {
    catalog.items.push(memory_item(view, &ownership));
  }
  // Global skills claim their canonical paths first, so a repository copy of one of them is dropped; the items list the
  // repository skills before the global ones.
  let mut global_items = Vec::new();
  for skill in &global_skills {
    if let Some(item) = skill_item(None, skill, &mut seen)? {
      global_items.push(item);
      for genre in genres(skill)? {
        if let Some(mut item) = skill_item(None, &genre, &mut seen)? {
          item.title = first_heading(&item.text).unwrap_or_else(|| genre.name.clone());
          global_items.push(item);
        }
      }
    }
  }
  for (repo, skill) in &repo_skills {
    if let Some(item) = skill_item(Some(repo.as_str()), skill, &mut seen)? {
      catalog.items.push(item);
    }
  }
  catalog.items.extend(global_items);
  Ok(catalog)
}

/// One skill directory: its name and the path of its skill file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SkillDir {
  name: String,
  skill_file: PathBuf,
}

/// The repository document at `path`, or `None` when the file does not exist, is a redirect stub, or was seen already.
fn repo_doc_item(
  repo: &str,
  path: &Path,
  seen: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<Option<Item>> {
  let Some(canonical) = existing_canonical(path)? else { return Ok(None) };
  if !seen.insert(canonical.clone()) {
    return Ok(None);
  }
  let text = read_text(&canonical)?;
  if text.len() <= REDIRECT_STUB_MAX_BYTES {
    return Ok(None);
  }
  let file = file_name(path)?;
  Ok(Some(Item {
    key: format!("repo:{repo}/{file}"),
    kind: Kind::RepoDoc,
    title: first_heading(&text).unwrap_or_else(|| file.clone()),
    path: Some(canonical),
    repo: Some(repo.to_string()),
    skill: None,
    topic: None,
    bytes: text.len(),
    text,
    match_triggers: BTreeSet::new(),
    ranking_tokens: BTreeSet::new(),
  }))
}

/// The memory entry as a catalog item.
fn memory_item(view: &MemoryEntryView, ownership: &Ownership) -> Item {
  Item {
    key: memory_ref(&view.id),
    kind: Kind::Memory,
    title: view.title.clone(),
    path: None,
    repo: None,
    skill: None,
    topic: Some(view.topic.clone()),
    bytes: view.body.len(),
    text: view.body.clone(),
    match_triggers: ownership.memory_triggers(&view.topic, &view.slug, &view.title),
    ranking_tokens: ranking_tokens(&view.slug, &view.title),
  }
}

/// The skill at `skill`, or `None` when its file was seen already under another path or its front matter does not
/// parse. A malformed front matter is logged and the skill skipped, so one bad file cannot fail every manager turn.
fn skill_item(
  repo: Option<&str>,
  skill: &SkillDir,
  seen: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<Option<Item>> {
  let Some(canonical) = existing_canonical(&skill.skill_file)? else { return Ok(None) };
  if !seen.insert(canonical.clone()) {
    return Ok(None);
  }
  let text = read_text(&canonical)?;
  let header = match skill_header(&text, &skill.skill_file) {
    Ok(header) => header,
    Err(error) => {
      tracing::warn!(
        target: "charliebot_tasks",
        path = %skill.skill_file.display(),
        error = %format!("{error:#}"),
        "skipping skill with malformed front matter"
      );
      return Ok(None);
    }
  };
  let (key, kind) = match repo {
    Some(repo) => (format!("skill:{repo}/{}", skill.name), Kind::RepoSkill),
    None => (format!("skill:{}", skill.name), Kind::GlobalSkill),
  };
  Ok(Some(Item {
    key,
    kind,
    title: if header.description.is_empty() {
      skill.name.clone()
    } else {
      header.description.clone()
    },
    path: Some(canonical),
    repo: repo.map(str::to_string),
    skill: Some(skill.name.clone()),
    topic: None,
    bytes: text.len(),
    text,
    match_triggers: skill_triggers(&skill.name),
    ranking_tokens: ranking_tokens(&skill.name, &header.description),
  }))
}

fn genres(skill: &SkillDir) -> anyhow::Result<Vec<SkillDir>> {
  let dir = skill.skill_file.with_file_name("genres");
  let entries = match fs::read_dir(&dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
  };
  let mut files = Vec::new();
  for entry in entries {
    let path = entry?.path();
    if let Some(stem) = file_name(&path)?.strip_suffix(".md")
      && path.is_file()
    {
      files.push(SkillDir { name: format!("{}/{stem}", skill.name), skill_file: path });
    }
  }
  files.sort_by(|a, b| a.name.cmp(&b.name));
  Ok(files)
}

/// The skill directories directly under `root` that hold a skill file. A missing root holds none.
fn skill_dirs(root: &Path) -> anyhow::Result<Vec<SkillDir>> {
  let mut skills = Vec::new();
  for dir in child_dirs_or_empty(root)? {
    let skill_file = dir.join(SKILL_FILE_NAME);
    skills.push(SkillDir { name: file_name(&dir)?, skill_file });
  }
  Ok(skills)
}

/// The skill header's description, read from the YAML front matter. A file without front matter has no description.
pub(super) fn skill_header(text: &str, path: &Path) -> anyhow::Result<SkillHeader> {
  let Some(rest) = text.strip_prefix("---\n") else { return Ok(SkillHeader::default()) };
  let Some(end) = rest.find("\n---") else { return Ok(SkillHeader::default()) };
  serde_yaml::from_str(&rest[..end])
    .with_context(|| format!("reading the skill header of {}", path.display()))
}

/// The child directories of `dir`, sorted by name.
fn child_dirs(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut dirs = Vec::new();
  for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
    let path = entry.with_context(|| format!("reading {}", dir.display()))?.path();
    if path.is_dir() {
      dirs.push(path);
    }
  }
  dirs.sort();
  Ok(dirs)
}

/// The child directories of `dir`, or none when `dir` does not exist.
fn child_dirs_or_empty(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  match fs::metadata(dir) {
    Ok(_) => child_dirs(dir),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error).with_context(|| format!("reading {}", dir.display())),
  }
}

/// The canonical path of `path`, or `None` when nothing exists there. A path that exists but cannot be resolved is an
/// error.
fn existing_canonical(path: &Path) -> anyhow::Result<Option<PathBuf>> {
  match fs::canonicalize(path) {
    Ok(canonical) => Ok(Some(canonical)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("resolving {}", path.display())),
  }
}

/// The text of an existing file. A file that cannot be read is an error.
pub fn read_text(path: &Path) -> anyhow::Result<String> {
  fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

fn file_name(path: &Path) -> anyhow::Result<String> {
  path
    .file_name()
    .and_then(|name| name.to_str())
    .map(str::to_string)
    .ok_or_else(|| anyhow::anyhow!("{} has no UTF-8 file name", path.display()))
}

/// The text of the first `# ` heading of a document.
fn first_heading(text: &str) -> Option<String> {
  text.lines().find_map(|line| line.strip_prefix("# ").map(|title| title.trim().to_string()))
}
