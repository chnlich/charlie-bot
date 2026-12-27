//! What a reply may name, link and cite. A colleague can open the repositories of the orgs that are public or internal, and
//! no other. A draft that names a private repository in a spelling that no shared source it cites holds, that names a
//! file of a private repository, that links a repository the colleague cannot open, or that cites a pull request closed
//! without a merge or replaced by a later one is refused, and a refused draft is handed over.

use std::sync::OnceLock;

use anyhow::Result;
use charliebot_core::github_rest::WEB_BASE;
use regex::Regex;

use super::decision::{Source, SourceKind};
use super::github::{GithubReader, PullStatus, Repository, linked_issues};

/// The most file-like words one reply may name. A reply that names more is refused, since each one is searched.
const MAX_PATHS: usize = 8;

/// The repositories of the orgs, by whether a colleague can open them.
#[derive(Default)]
pub struct Names {
  /// Public or internal: a colleague can open these.
  visible: Vec<String>,
  /// Private, or of a visibility GitHub does not show: a colleague cannot open these. Archived ones are kept too.
  private: Vec<String>,
}

impl Names {
  pub fn of(listed: &[Repository]) -> Self {
    let mut names = Self::default();
    for repo in listed {
      match repo.visibility.as_deref() {
        Some("public" | "internal") => names.visible.push(repo.full_name.clone()),
        _ => names.private.push(repo.full_name.clone()),
      }
    }
    names
  }

  fn is_private(&self, full_name: &str) -> bool {
    self.private.iter().any(|name| name.eq_ignore_ascii_case(full_name))
  }

  fn is_visible(&self, full_name: &str) -> bool {
    self.visible.iter().any(|name| name.eq_ignore_ascii_case(full_name))
  }
}

/// Why the draft `reply` cannot go out, as a fixed description; None when every name, link and cited pull request is one a
/// colleague can open and read as current. `github` is None when no org is read, and then nothing outside can be checked.
/// `shared_texts` are the texts of the shared sources that the reply cites: a private repository's name is allowed only
/// when one of them holds the name.
pub async fn refusal(
  github: Option<&GithubReader>,
  names: &Names,
  orgs: &[String],
  reply: &str,
  sources: &[Source],
  shared_texts: &[String],
) -> Result<Option<&'static str>> {
  let names_private = |full: &String| {
    names_repository(reply, full) && !shared_texts.iter().any(|text| names_repository(text, full))
  };
  if names.private.iter().any(names_private) {
    return Ok(Some("a private repository is named"));
  }
  for (owner, repo) in repository_links(reply) {
    let full_name = format!("{owner}/{repo}");
    if names.is_private(&full_name) {
      return Ok(Some("a repository colleagues cannot open is linked"));
    }
    if names.is_visible(&full_name) {
      continue;
    }
    let Some(github) = github else {
      return Ok(Some("a repository that cannot be checked is linked"));
    };
    match github.visibility(&full_name).await? {
      Some(visibility) if matches!(visibility.as_str(), "public" | "internal") => {}
      _ => return Ok(Some("a repository colleagues cannot open is linked")),
    }
  }
  let paths = path_words(reply);
  if !paths.is_empty() {
    let Some(github) = github else {
      return Ok(Some("a file that cannot be checked is named"));
    };
    if paths.len() > MAX_PATHS {
      return Ok(Some("too many files are named to check"));
    }
    for path in &paths {
      if let Some(reason) = private_file(github, names, orgs, path).await? {
        return Ok(Some(reason));
      }
    }
  }
  let mut cited = linked_issues(reply);
  for source in sources.iter().filter(|source| source.kind == SourceKind::GithubPull) {
    cited.extend(source.link.as_deref().map(linked_issues).unwrap_or_default());
  }
  for (owner, repo, number) in cited {
    let Some(github) = github else {
      return Ok(Some("a pull request that cannot be checked is cited"));
    };
    let full_name = format!("{owner}/{repo}");
    match github.pull_status(&full_name, number).await? {
      // Not a pull request: an issue is cited as itself and has no state to check.
      None => continue,
      Some(PullStatus::ClosedUnmerged) => {
        return Ok(Some("a pull request closed without a merge is cited"));
      }
      Some(PullStatus::Open | PullStatus::Merged) => {}
    }
    let later = github.pulls_after(&full_name, number).await?;
    if later.iter().any(|(_, body)| replaces(body, number)) {
      return Ok(Some("a pull request that a later one replaces is cited"));
    }
  }
  Ok(None)
}

/// The reason a search finds `path` in a private repository of an org, or None when it does not.
async fn private_file(
  github: &GithubReader,
  names: &Names,
  orgs: &[String],
  path: &str,
) -> Result<Option<&'static str>> {
  let trimmed = path.trim_end_matches('/');
  let leaf = trimmed.rsplit('/').next().unwrap_or(trimmed);
  for org in orgs {
    for file in github.search_code(leaf, &format!("org:{org}")).await? {
      if names.is_private(&file.full_name) && file.path.contains(trimmed) {
        return Ok(Some("a file of a private repository is named"));
      }
    }
  }
  Ok(None)
}

/// Whether `text` names the repository `full_name`, by its full name or its bare name, in any spelling: in any case, joined,
/// or split by a hyphen, a space or an underscore. The words of `text` are its runs of letters and digits, and a name is
/// named by consecutive words that join to it.
fn names_repository(text: &str, full_name: &str) -> bool {
  let bare = full_name.rsplit('/').next().unwrap_or(full_name);
  let words: Vec<String> = text
    .split(|c: char| !c.is_alphanumeric())
    .filter(|word| !word.is_empty())
    .map(str::to_lowercase)
    .collect();
  [full_name, bare].into_iter().any(|name| {
    let wanted = joined_lowercase(name);
    (0..words.len()).any(|start| joins_to(&words[start..], &wanted))
  })
}

/// The letters and digits of `name` in lower case: how its words read once they are joined.
fn joined_lowercase(name: &str) -> String {
  name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether the leading words of `words` join, in order, to exactly `wanted`.
fn joins_to(words: &[String], wanted: &str) -> bool {
  let mut joined = String::new();
  for word in words {
    joined.push_str(word);
    if joined.len() >= wanted.len() {
      return joined == wanted;
    }
    if !wanted.starts_with(&joined) {
      return false;
    }
  }
  false
}

/// The owner and repository of each GitHub repository link in `text`.
fn repository_links(text: &str) -> Vec<(String, String)> {
  static LINK: OnceLock<Regex> = OnceLock::new();
  let pattern = LINK.get_or_init(|| {
    Regex::new(&format!(r"{}([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)", regex::escape(WEB_BASE)))
      .expect("the link pattern is valid")
  });
  pattern
    .captures_iter(text)
    .map(|captures| (captures[1].to_string(), captures[2].trim_end_matches('.').to_string()))
    .collect()
}

/// The file-like words of `text`, without its links: a path of three or more segments, a path that ends in a slash, or a
/// path whose last segment has an extension. Each is listed once.
fn path_words(text: &str) -> Vec<String> {
  static URL: OnceLock<Regex> = OnceLock::new();
  static PATH: OnceLock<Regex> = OnceLock::new();
  let url = URL.get_or_init(|| Regex::new(r"https?://\S+").expect("the URL pattern is valid"));
  let path = PATH.get_or_init(|| {
    Regex::new(r"[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+/?").expect("the path pattern is valid")
  });
  let without_links = url.replace_all(text, " ");
  let mut words: Vec<String> = Vec::new();
  for found in path.find_iter(&without_links) {
    // A full stop that ends the sentence is not part of the path.
    let word = found.as_str().trim_end_matches('.');
    let segments = word.trim_end_matches('/').split('/').count();
    let leaf = word.rsplit('/').next().unwrap_or(word);
    let has_extension = leaf.contains('.');
    let is_path = segments >= 3 || word.ends_with('/') || has_extension;
    if is_path && !words.iter().any(|known| known == word) {
      words.push(word.to_string());
    }
  }
  words
}

/// Whether `body` says that it replaces pull request `number`, as in "replaces #n" or "supersedes <link to pull n>".
fn replaces(body: &str, number: u64) -> bool {
  let pattern = format!(r"(?i)(?:replac|supersed)\w*\W+(?:\S*/pull/)?#?{number}\b");
  Regex::new(&pattern).expect("a number makes a valid pattern").is_match(body)
}

#[cfg(test)]
mod tests {
  use super::{names_repository, path_words, replaces};

  #[test]
  fn a_private_name_is_named_in_every_spelling_and_another_word_is_not() {
    let full = "example-org/private-tool";
    for spelling in [
      "private-tool",
      "PrivateTool",
      "private tool",
      "PRIVATE_TOOL",
      "privatetool",
      "example-org/private-tool",
    ] {
      assert!(names_repository(&format!("The notes are in the {spelling}."), full), "{spelling}");
    }
    assert!(!names_repository("The notes are in the private-tools repo.", full));
    assert!(!names_repository("The notes are in the privatetoolkit repo.", full));
    assert!(!names_repository("The notes are in the private repo.", full));
  }

  #[test]
  fn a_path_is_a_file_or_a_directory_and_a_link_or_a_word_pair_is_not() {
    let words = path_words(
      "see app/copstate/loop.py, backend/app/copnotify/ and and/or, not https://github.com/o/r/blob/main/x.md",
    );
    assert_eq!(
      words,
      vec!["app/copstate/loop.py".to_string(), "backend/app/copnotify/".to_string()]
    );
    assert_eq!(
      path_words("The release notes are in app/copstate/loop.py."),
      vec!["app/copstate/loop.py"]
    );
  }

  #[test]
  fn a_later_pull_request_that_replaces_a_number_is_recognized_and_a_longer_number_is_not() {
    assert!(replaces("Replaces #451, which needs a rebase.", 451));
    assert!(replaces("supersedes https://github.com/o/r/pull/451", 451));
    assert!(!replaces("Replaces #4510.", 451));
    assert!(!replaces("Mentions #451 only.", 451));
  }
}
