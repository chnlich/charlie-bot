use super::*;

#[test]
fn github_owner_repo_names_only_github_remotes() {
  assert_eq!(github_owner_repo("git@github.com:example/repo.git").as_deref(), Some("example/repo"));
  assert_eq!(
    github_owner_repo("https://github.com/example/repo.git").as_deref(),
    Some("example/repo")
  );
  assert_eq!(github_owner_repo("git@gitlab.com:example/repo.git"), None);
  assert_eq!(github_owner_repo("https://github.com/example"), None);
  assert_eq!(github_owner_repo("https://github.com/example/repo/extra"), None);
}

#[test]
fn same_github_repo_names_one_repository_in_each_url_form_and_letter_case() {
  for url in [
    "https://github.com/example/repo",
    "https://github.com/example/repo.git",
    "https://github.com/EXAMPLE/repo/",
    "git@github.com:example/repo.git",
    "ssh://git@github.com:22/example/repo",
  ] {
    assert!(same_github_repo(url, "example/repo"), "{url}");
    assert!(same_github_repo(url, "Example/Repo"), "{url}");
  }
  for (url, owner_repo) in [
    ("https://github.com/example/other", "example/repo"),
    ("git@github.com:example/repo/extra", "example/repo"),
    ("git@gitlab.com:example/repo.git", "example/repo"),
    ("/srv/git/repo.git", "example/repo"),
  ] {
    assert!(!same_github_repo(url, owner_repo), "{url}");
  }
}

#[test]
fn owner_repo_parts_refuses_unsafe_names() {
  assert_eq!(owner_repo_parts("example/repo"), Some(("example", "repo")));
  assert_eq!(owner_repo_parts("example"), None);
  assert_eq!(owner_repo_parts("example/repo/extra"), None);
  assert_eq!(owner_repo_parts("../repo"), None);
  assert_eq!(owner_repo_parts("example/.."), None);
  assert_eq!(owner_repo_parts("ex ample/repo"), None);
}

#[test]
fn visibility_words_map_private_and_internal_only() {
  assert_eq!(visibility_of("private"), Visibility::Private);
  assert_eq!(visibility_of("internal"), Visibility::Private);
  assert_eq!(visibility_of("public"), Visibility::Public);
  assert_eq!(visibility_of("unknown"), Visibility::Public);
  assert_eq!(visibility_of(""), Visibility::Public);
}

#[test]
fn pattern_warning_names_the_place_and_the_match() {
  let report = "Leak hit in commit abc123 message (host patterns):\nmadeup-private-word\n";
  let warning = pattern_warning(report);
  assert!(warning.contains("commit abc123 message"));
  assert!(warning.contains("madeup-private-word"));
  assert!(warning.contains("made-up sample"));
}
