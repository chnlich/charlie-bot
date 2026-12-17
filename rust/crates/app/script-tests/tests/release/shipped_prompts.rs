//! The prompt files that the shipped cron defaults name must be installed by a release, under a checksum. The fixture
//! copies each of them from this repository (`world::shipped_prompt_files`), so a default that names a file outside the
//! installed trees, such as a program under `dev/improve/`, fails here.

use std::fs;

use super::world::{World, shipped_prompt_files};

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
