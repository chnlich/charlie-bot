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
