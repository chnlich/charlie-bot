//! The prompt files that the shipped cron defaults name must be installed by a release, under a checksum. The fixture
//! copies each of them from this repository (`world::shipped_prompt_files`), so a default that names a file outside the
//! installed trees, such as a program under `dev/improve/`, fails here.

use std::fs;

use super::git;
use super::world::{DEV_CRON_PROMPTS, OLD_CRON_PROMPT_LINKS, World, shipped_prompt_files};

#[test]
#[ignore = "integration"]
fn test_every_relative_prompt_file_of_the_shipped_cron_defaults_is_installed_and_checksummed() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  let release = world.releases.join(&world.on_main);
  let checksums =
    fs::read_to_string(release.join("sha256sums.txt")).expect("the installed checksums");
  let files = shipped_prompt_files();
  assert!(!files.is_empty(), "the shipped cron defaults name no relative prompt file");
  for file in files {
    assert!(release.join(&file).is_file(), "the release does not install {file}");
    assert!(checksums.contains(&format!("  {file}\n")), "{file} has no checksum: {checksums}");
  }
}

/// A host cron file names a development cron prompt by its `dev/cron/` path or by the old `prompts/cron/` link. The
/// release holds both, and both read the same text.
#[test]
#[ignore = "integration"]
fn test_a_release_installs_the_dev_cron_prompts_and_the_old_paths_read_the_same_text() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  let release = world.releases.join(&world.on_main);
  let checksums =
    fs::read_to_string(release.join("sha256sums.txt")).expect("the installed checksums");
  for file in DEV_CRON_PROMPTS {
    assert!(release.join(file).is_file(), "the release does not install {file}");
    assert!(checksums.contains(&format!("  {file}\n")), "{file} has no checksum: {checksums}");
  }
  let read = |file: &str| fs::read_to_string(release.join(file)).expect("an installed prompt");
  assert_eq!(read(OLD_CRON_PROMPT_LINKS[0]), read(DEV_CRON_PROMPTS[0]));
  assert_eq!(read(OLD_CRON_PROMPT_LINKS[1]), read(DEV_CRON_PROMPTS[2]));
}

/// A pruned release is installed again from its commit, which may be older than a served prompt directory.
#[test]
#[ignore = "integration"]
fn test_a_commit_without_dev_cron_still_installs() {
  let world = World::new();
  let mut remove = vec!["rm", "-r", "-q", "dev/cron"];
  remove.extend(OLD_CRON_PROMPT_LINKS);
  git(&world.env, &world.repo, &remove);
  git(&world.env, &world.repo, &["commit", "-q", "-m", "a commit without dev/cron"]);
  let older = git(&world.env, &world.repo, &["rev-parse", "HEAD"]);
  world.push_origin_main(&older);
  let mut behavior = world.gh_defaults();
  behavior.runs = behavior.runs.replace(&world.on_main, &older);
  world.write_gh(&behavior);

  let run = world.release(&older);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&older).join("dev/improve/direction.md").is_file());
}
