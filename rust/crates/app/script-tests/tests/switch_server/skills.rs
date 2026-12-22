//! The skill sync a finished switch runs (sync_skills of scripts/switch/skill-sync.sh): once the new server answers
//! and the checks pass, the clone's scripts/sync-skills.sh brings the agent skill directories in line with the
//! skills/ of the commit the switch leaves live. A switch back runs the same step in the restored release's own
//! tree. Each test switches for real, so the sync runs against the release commits the fixture clone holds.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use serde_json::json;

use super::world::{World, install_release, write_behavior};

/// A commit on top of the clone's old commit that adds `skills/<name>`; the clone returns to its old commit, as a
/// fresh world starts.
fn commit_added_skill(world: &World, name: &str) -> String {
  let skill = world.clone.join("skills").join(name);
  fs::create_dir_all(&skill).expect("the skill directory");
  fs::write(
    skill.join("SKILL.md"),
    format!("---\nname: {name}\ndescription: a switch-test skill\n---\n"),
  )
  .expect("the skill file");
  world.git(&world.clone, &["add", "skills"]);
  let message = format!("add the {name} skill");
  world.git(&world.clone, &["commit", "-q", "-m", message.as_str()]);
  let sha = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(&world.clone, &["checkout", "-q", world.old_sha.as_str()]);
  sha
}

/// The home's ancestor skill root, the one target a non-default home's sync writes.
fn ancestor_skills(world: &World) -> PathBuf {
  world.home.join(".claude/skills")
}

#[test]
#[ignore = "integration"]
fn test_a_switch_syncs_the_skill_the_target_commit_adds() {
  let world = World::new();
  let target = commit_added_skill(&world, "added-skill");
  install_release(&world.releases, &target);
  // A stale link the sync removes: it names a skill no source holds.
  let links = ancestor_skills(&world);
  fs::create_dir_all(&links).expect("the ancestor skills directory");
  symlink(world.clone.join("skills/gone-skill"), links.join("gone-skill")).expect("the stale link");
  let pane = world.start_pane();
  world.start_server(&pane);

  let run = world.switch(&["rust", &target]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(
    fs::read_link(links.join("added-skill")).expect("the added skill's link"),
    world.clone.join("skills/added-skill")
  );
  assert!(!links.join("gone-skill").is_symlink(), "the stale link stayed");
  let report = world.report(&run);
  assert!(report.contains("skill sync: the agent skill directories match"), "{report}");
}

#[test]
#[ignore = "integration"]
fn test_a_switch_back_syncs_the_skills_of_the_release_it_restores() {
  let world = World::new();
  let restored = commit_added_skill(&world, "restored-skill");
  install_release(&world.releases, &restored);
  let failed = commit_added_skill(&world, "failed-skill");
  install_release(&world.releases, &failed);
  // The failed release's server never readies, so the forward switch hands off to the restored release's own
  // switch, which syncs once its server answers.
  write_behavior(&world.releases.join(&failed), &[("reaches_ready", json!(false))]);
  let pane = world.start_pane();
  world.start_server(&pane);

  let forward = world.switch(&["rust", &restored]);
  assert_eq!(forward.code, 0, "{}", world.report(&forward));
  assert!(ancestor_skills(&world).join("restored-skill").is_symlink());

  // A host skill that appears before the rollback: only a sync that runs after it can link it.
  let host_skill = world.home.join("skills/host-added");
  fs::create_dir_all(&host_skill).expect("the host skill directory");
  fs::write(host_skill.join("SKILL.md"), "---\nname: host-added\n---\n").expect("the host skill");
  let links = ancestor_skills(&world);

  let back = world.switch(&["rust", &failed]);

  let report = world.report(&back);
  assert_eq!(back.code, 2, "{report}");
  assert!(
    report.contains(&format!("switched back: rust {restored} serves port {}", world.port)),
    "{report}"
  );
  // The failed forward never reached its sync, so the host skill's link is the switch back's own work.
  assert!(links.join("host-added").is_symlink(), "the switch back's sync did not run: {report}");
  assert!(links.join("restored-skill").is_symlink(), "{report}");
  assert!(!links.join("failed-skill").is_symlink(), "{report}");
  assert_eq!(
    back.stdout.matches("skill sync: the agent skill directories match").count(),
    1,
    "{report}"
  );
  assert!(
    report.contains(&format!("skill sync: the agent skill directories match rust {restored}")),
    "{report}"
  );
}

#[test]
#[ignore = "integration"]
fn test_a_failed_skill_sync_keeps_the_switch_verdict_and_is_named() {
  let world = World::new();
  let target = commit_added_skill(&world, "added-skill");
  install_release(&world.releases, &target);
  let pane = world.start_pane();
  world.start_server(&pane);
  // The discovery probe writes no debug line, so sync-skills.sh exits 1 after it links the skills.
  world.sandbox.stub("claude", "exit 1\n");

  let run = world.switch(&["rust", &target]);

  let report = world.report(&run);
  assert_eq!(run.code, 0, "{report}");
  assert!(
    ancestor_skills(&world).join("added-skill").is_symlink(),
    "the sync still linked the skills: {report}"
  );
  assert!(report.contains("WARNING: skill sync failed"), "{report}");
  assert!(run.stdout.contains("SWITCH COMPLETE:"), "{report}");
  // The script's final output is the log's tail: the SWITCH COMPLETE line names the failed sync.
  assert!(run.stdout.contains("skill sync failed (exit 1)"), "{}", run.describe());
}
