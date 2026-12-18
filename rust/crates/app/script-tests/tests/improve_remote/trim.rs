//! The round-start cache trim of dev/improve/target-cache.sh, which remote-runner.sh runs in a round's scope before the
//! round's agent: the build directories of the round's own clone, which the trim removes first, the pinned target
//! cache's cap, the free-space floor, and the idle caches of the other directions that the floor step may remove.

use super::*;

/// The direction of the cache trim tests, and a neighbour whose cache the trim must leave alone.
const TRIM_DIRECTION: &str = "target_trim";
const NEIGHBOR_DIRECTION: &str = "target_neighbor";

/// The files that `write_target_cache` writes, relative to a direction's cache.
const CACHE_FILES: [&str; 5] = [
  "debug/incremental/session.o",
  "debug/deps/libcached.rlib",
  "release/deps/libcached.rlib",
  "after/debug/incremental/session.o",
  "after/debug/deps/libcached.rlib",
];

/// The log of one round's cache trim: each `du` and `df` call, ending in `started` or `unstarted`.
fn trim_log(world: &World, launch_id: &str) -> PathBuf {
  world.sandbox.root().join("trim").join(launch_id).join("log")
}

fn cache_root(world: &World) -> PathBuf {
  world.remote_home.join(".cache/improve-target")
}

/// The runner's in-scope trim for a round of `TRIM_DIRECTION`, with the cache's sizes and the free space that the stubs
/// report, as comma-separated lists of calls.
fn run_trim(world: &World, launch_id: &str, cache_mib: &str, free_mib: &str) -> harness::Run {
  run_in_scope_for(
    world,
    launch_id,
    TRIM_DIRECTION,
    "claude",
    &[("FAKE_DU_MIB", cache_mib.to_string()), ("FAKE_DF_MIB", free_mib.to_string())],
  )
}

/// The runner's in-scope trim for a round of `TRIM_DIRECTION` with a 1 GiB own cache, and `extra` set over the stubs.
fn run_trim_with(world: &World, launch_id: &str, extra: &[(&str, String)]) -> harness::Run {
  let mut stubs = vec![("FAKE_DU_MIB", "1000".to_string())];
  stubs.extend(extra.iter().map(|(name, value)| (*name, value.clone())));
  run_in_scope_for(world, launch_id, TRIM_DIRECTION, "claude", &stubs)
}

/// The free-space line that the trim logs before or after its steps, for `free` MiB against `floor`.
fn free_space_log(when: &str, free: u64, floor: u64) -> String {
  format!(
    "improve runner: target floor: free space {when} the trim: free={free}MiB floor={floor}MiB"
  )
}

/// The free-space floor of `dev/improve/target-cache.sh` in MiB. The script's constant is read, so the trim tests
/// follow its measured value.
fn trim_floor_mib() -> u64 {
  let script = harness::repo_root().join("dev/improve/target-cache.sh");
  let output = std::process::Command::new("bash")
    .arg("-c")
    .arg("source \"$1\" && printf '%s' \"$TARGET_FREE_FLOOR_MIB\"")
    .arg("bash")
    .arg(&script)
    .output()
    .expect("bash reads the trim's floor");
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout)
    .expect("the floor is text")
    .parse()
    .expect("the floor is a whole number of MiB")
}

/// Writes a direction's cache: the debug and release profiles of the direction's own target tree, and a second target
/// tree one level down, as the perf direction keeps one per side under its cache. Returns the direction's cache
/// directory.
fn write_target_cache(world: &World, direction: &str) -> PathBuf {
  let target = cache_root(world).join(direction);
  if target.exists() {
    fs::remove_dir_all(&target).expect("remove the previous target fixture");
  }
  fs::create_dir_all(target.join("debug/incremental")).expect("the incremental cache");
  fs::create_dir_all(target.join("debug/deps")).expect("the debug dependencies");
  fs::create_dir_all(target.join("release/deps")).expect("the release dependencies");
  fs::create_dir_all(target.join("after/debug/incremental"))
    .expect("the nested tree's incremental cache");
  fs::create_dir_all(target.join("after/debug/deps")).expect("the nested tree's dependencies");
  fs::write(target.join("debug/incremental/session.o"), "incremental")
    .expect("the incremental object");
  fs::write(target.join("debug/deps/libcached.rlib"), "debug").expect("the debug product");
  fs::write(target.join("release/deps/libcached.rlib"), "release").expect("the release product");
  fs::write(target.join("after/debug/incremental/session.o"), "incremental")
    .expect("the nested incremental object");
  fs::write(target.join("after/debug/deps/libcached.rlib"), "after")
    .expect("the nested tree's product");
  target
}

/// The round's cache trim keeps the cache under its cap: the incremental data goes first, and the whole target only
/// when the incremental data does not bring it under.
#[test]
#[ignore = "integration"]
fn a_round_cache_stays_under_its_cap_and_discards_incremental_data_before_the_target() {
  let world = World::new();
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let under_cap = run_trim(&world, "20261127T090000Z-1-401", "100000", "1048576");
  assert_eq!(under_cap.code, 0, "{}", under_cap.describe());
  assert!(
    stderr(&under_cap).contains(
      "improve runner: target cache: before=100000MiB action=none after=100000MiB cap=131072MiB"
    ),
    "{}",
    under_cap.describe()
  );
  assert!(target.join("debug/incremental/session.o").is_file(), "{}", under_cap.describe());
  assert!(target.join("debug/deps/libcached.rlib").is_file(), "{}", under_cap.describe());
  assert!(target.join("after/debug/incremental/session.o").is_file(), "{}", under_cap.describe());

  let target = write_target_cache(&world, TRIM_DIRECTION);
  let incremental_only = run_trim(&world, "20261127T090000Z-1-402", "131073,100000", "1048576");
  assert_eq!(incremental_only.code, 0, "{}", incremental_only.describe());
  assert!(
    stderr(&incremental_only)
      .contains("improve runner: target cache: before=131073MiB action=incremental after=100000MiB cap=131072MiB"),
    "{}",
    incremental_only.describe()
  );
  assert!(!target.join("debug/incremental").exists(), "{}", incremental_only.describe());
  assert!(!target.join("after/debug/incremental").exists(), "{}", incremental_only.describe());
  assert!(target.join("debug/deps/libcached.rlib").is_file(), "{}", incremental_only.describe());
  assert!(target.join("release/deps/libcached.rlib").is_file(), "{}", incremental_only.describe());
  assert!(
    target.join("after/debug/deps/libcached.rlib").is_file(),
    "{}",
    incremental_only.describe()
  );

  let target = write_target_cache(&world, TRIM_DIRECTION);
  let whole_target = run_trim(&world, "20261127T090000Z-1-403", "131073,131073", "1048576");
  assert_eq!(whole_target.code, 0, "{}", whole_target.describe());
  assert!(
    stderr(&whole_target)
      .contains("improve runner: target cache: before=131073MiB action=incremental+directory after=0MiB cap=131072MiB"),
    "{}",
    whole_target.describe()
  );
  assert!(!target.exists(), "{}", whole_target.describe());
}

/// Free space above the floor leaves the round's cache alone, and the round starts its agent. The launch logs the free
/// space before and after the trim, although the trim removes nothing.
#[test]
#[ignore = "integration"]
fn a_round_above_the_free_space_floor_removes_nothing_from_its_cache() {
  let world = World::new();
  let target = write_target_cache(&world, TRIM_DIRECTION);
  // A quarter of the floor above it.
  let floor = trim_floor_mib();
  let above = floor + floor / 4;
  let run = run_trim(&world, "20261127T090000Z-1-411", "1000", &above.to_string());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(stderr(&run).contains(&free_space_log("before", above, floor)), "{}", run.describe());
  assert!(stderr(&run).contains(&free_space_log("after", above, floor)), "{}", run.describe());
  assert!(!stderr(&run).contains("removed the"), "{}", run.describe());
  assert!(target.join("debug/incremental/session.o").is_file(), "{}", run.describe());
  assert!(target.join("debug/deps/libcached.rlib").is_file(), "{}", run.describe());
  assert!(target.join("after/debug/incremental/session.o").is_file(), "{}", run.describe());
  assert!(
    world.sandbox.root().join("scope-env.txt").is_file(),
    "the round did not start its agent: {}",
    run.describe()
  );
}

/// Below the floor, the round removes its own incremental data first, the nested tree's included, and re-reads the free
/// space: here that brings the filesystem above the floor, so the target stays. The own cache's size lifts the
/// projection above the floor, so the trim proceeds, and the free space is logged before and after it.
#[test]
#[ignore = "integration"]
fn a_round_below_the_free_space_floor_removes_its_incremental_data_first() {
  let world = World::new();
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let floor = trim_floor_mib();
  // A quarter of the floor below it: the start, then the floor step's own start after the cap trim. The incremental
  // data goes, and the free space reads a quarter of the floor above it.
  let below = floor - floor / 4;
  let above = floor + floor / 4;
  let run =
    run_trim(&world, "20261127T090000Z-1-412", "20000", &format!("{below},{below},{above}"));
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(stderr(&run).contains(&free_space_log("before", below, floor)), "{}", run.describe());
  assert!(stderr(&run).contains(&free_space_log("after", above, floor)), "{}", run.describe());
  assert!(
    stderr(&run).contains(&format!(
      "improve runner: target floor: removed the incremental data: free={above}MiB floor={floor}MiB"
    )),
    "{}",
    run.describe()
  );
  assert!(!stderr(&run).contains("removed the target directory"), "{}", run.describe());
  assert!(!target.join("debug/incremental").exists(), "{}", run.describe());
  assert!(!target.join("after/debug/incremental").exists(), "{}", run.describe());
  assert!(target.join("debug/deps/libcached.rlib").is_file(), "{}", run.describe());
  assert!(target.join("release/deps/libcached.rlib").is_file(), "{}", run.describe());
  assert!(target.join("after/debug/deps/libcached.rlib").is_file(), "{}", run.describe());
  assert!(
    world.sandbox.root().join("scope-env.txt").is_file(),
    "the round did not start its agent: {}",
    run.describe()
  );
}

/// Below the floor after the round's own trims, the round removes the idle cache of each listed direction it may trim,
/// names the free space and the floor, and stops before any build. The cache of a direction whose round runs stays, and
/// so does the cache of an entry that is no listed direction.
#[test]
#[ignore = "integration"]
fn a_round_below_the_floor_removes_every_idle_cache_it_may_trim_and_stops_before_any_build() {
  let world = World::new();
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let unlisted = write_target_cache(&world, NEIGHBOR_DIRECTION);
  let running = write_target_cache(&world, "ux");
  let idle = write_target_cache(&world, "decoupling");
  let floor = trim_floor_mib();
  // Readings: the start, the floor step's start, after the own incremental data, after the own target; then the idle
  // cache's incremental data and its whole directory; then the trim's reading after the step. Every reading is still
  // below the floor. The own cache and the idle cache together lift the projection above the floor, so the trim
  // proceeds.
  let below = floor - floor / 4;
  let middle = floor - floor / 8;
  let deepest = floor - floor / 16;
  let mut leader = spawn_live_round(&world, "ux");
  let run = run_trim_with(
    &world,
    "20261127T090000Z-1-413",
    &[
      ("FAKE_DU_BY_NAME", "ux=139000,decoupling=40000".to_string()),
      ("FAKE_DF_MIB", format!("{below},{below},{below},{below},{middle},{deepest}")),
    ],
  );
  stop_live_round(&mut leader);
  assert_eq!(run.code, 1, "{}", run.describe());
  let text = stderr(&run);
  assert!(text.contains(&free_space_log("before", below, floor)), "{}", run.describe());
  assert!(text.contains(&free_space_log("after", deepest, floor)), "{}", run.describe());
  assert!(
    text.contains("improve runner: target floor: keeps the cache of ux: its round runs"),
    "{}",
    run.describe()
  );
  assert!(
    text.contains(&format!(
      "improve runner: target floor: removed the target directory of decoupling: free={deepest}MiB floor={floor}MiB"
    )),
    "{}",
    run.describe()
  );
  let stop = format!(
    "the round stops before any build: free space on {} is {deepest}MiB, below the floor of {floor}MiB, after every \
     cache that may be trimmed is removed",
    cache_root(&world).display(),
  );
  assert!(
    text.contains(&stop),
    "the stop does not name the free space and the floor: {}",
    run.describe()
  );
  assert!(!target.exists(), "{}", run.describe());
  assert!(!idle.exists(), "the idle cache of decoupling stayed: {}", run.describe());
  assert!(
    running.join("debug/deps/libcached.rlib").is_file(),
    "the cache of a running round went: {}",
    run.describe()
  );
  assert!(
    unlisted.join("debug/deps/libcached.rlib").is_file(),
    "an unlisted entry went: {}",
    run.describe()
  );
  assert!(
    !world.sandbox.root().join("scope-env.txt").exists(),
    "the round started its agent: {}",
    run.describe()
  );
}

/// Below the floor, a trim whose projected free space stays below the floor removes nothing: the direction's own cache
/// and the idle cache of the other direction stay whole, and one stop line names the free space, the trimmable total,
/// the projected free space and the floor. The running round's cache is not trimmable, so the total leaves it out.
#[test]
#[ignore = "integration"]
fn a_round_whose_projected_free_space_stays_below_the_floor_removes_no_cache() {
  let world = World::new();
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let running = write_target_cache(&world, "ux");
  let idle = write_target_cache(&world, "decoupling");
  let floor = trim_floor_mib();
  let below = floor - floor / 4;
  // The own cache is 1000 MiB and the idle cache 5000 MiB; the running cache's 139000 MiB is not counted.
  let projected = below + 6000;
  let mut leader = spawn_live_round(&world, "ux");
  let run = run_trim_with(
    &world,
    "20261127T090000Z-1-420",
    &[
      ("FAKE_DU_BY_NAME", "ux=139000,decoupling=5000".to_string()),
      ("FAKE_DF_MIB", below.to_string()),
    ],
  );
  stop_live_round(&mut leader);
  assert_eq!(run.code, 1, "{}", run.describe());
  let text = stderr(&run);
  let stop = format!(
    "the round stops before any build and removes no cache: free space on {} is {below}MiB, the trimmable caches hold \
     6000MiB, the projected free space is {projected}MiB, below the floor of {floor}MiB",
    cache_root(&world).display(),
  );
  assert!(text.contains(&stop), "the stop does not name the four numbers: {}", run.describe());
  assert!(text.contains(&free_space_log("before", below, floor)), "{}", run.describe());
  assert!(text.contains(&free_space_log("after", below, floor)), "{}", run.describe());
  assert!(!text.contains("removed the"), "a cache was removed: {}", run.describe());
  for cache in [&target, &running, &idle] {
    for file in CACHE_FILES {
      assert!(cache.join(file).is_file(), "{} went: {}", cache.display(), run.describe());
    }
  }
  assert!(
    !world.sandbox.root().join("scope-env.txt").exists(),
    "the round started its agent: {}",
    run.describe()
  );
}

/// Below the trim goal, the round takes the largest idle cache first, and inside it the incremental data before the
/// whole directory. The removal stops at the first reading at or above the goal, so the smaller idle caches stay.
#[test]
#[ignore = "integration"]
fn a_round_below_the_floor_takes_the_largest_idle_cache_first_and_its_incremental_data_before_its_directory()
 {
  let world = World::new();
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let largest = write_target_cache(&world, "decoupling");
  let middle = write_target_cache(&world, "ux");
  let smallest = write_target_cache(&world, "perf");
  let floor = trim_floor_mib();
  // The trim goal of the script, read the way the floor is read. The largest cache's whole directory brings the free
  // space to the goal, so the removal stops there.
  let goal = {
    let output = std::process::Command::new("bash")
      .arg("-c")
      .arg("source \"$1\" && printf '%s' \"$TARGET_TRIM_GOAL_MIB\"")
      .arg("bash")
      .arg(harness::repo_root().join("dev/improve/target-cache.sh"))
      .output()
      .expect("bash reads the trim goal");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout)
      .expect("the goal is text")
      .parse::<u64>()
      .expect("the goal is a whole number of MiB")
  };
  // Readings: the start, the floor step's start, after the own incremental data, after the own target, after the
  // largest cache's incremental data (still below the goal), after its whole directory (at the goal).
  let below = floor - floor / 4;
  let run = run_trim_with(
    &world,
    "20261127T090000Z-1-416",
    &[
      ("FAKE_DU_BY_NAME", "decoupling=139000,ux=40000,perf=1500".to_string()),
      ("FAKE_DF_MIB", format!("{below},{below},{below},{below},{},{goal}", floor - floor / 8)),
    ],
  );
  assert_eq!(run.code, 0, "{}", run.describe());
  let text = stderr(&run);
  let incremental = text
    .find("improve runner: target floor: removed the incremental data of decoupling:")
    .unwrap_or_else(|| panic!("no incremental removal of decoupling: {}", run.describe()));
  let directory = text
    .find("improve runner: target floor: removed the target directory of decoupling:")
    .unwrap_or_else(|| panic!("no directory removal of decoupling: {}", run.describe()));
  assert!(
    incremental < directory,
    "the directory went before the incremental data: {}",
    run.describe()
  );
  assert!(!largest.exists(), "{}", run.describe());
  assert!(
    !text.contains("of ux"),
    "the middle cache was trimmed after the goal was met: {}",
    run.describe()
  );
  assert!(
    !text.contains("of perf"),
    "the smallest cache was trimmed after the goal was met: {}",
    run.describe()
  );
  assert!(middle.join("debug/deps/libcached.rlib").is_file(), "{}", run.describe());
  assert!(smallest.join("debug/deps/libcached.rlib").is_file(), "{}", run.describe());
  assert!(!target.exists(), "{}", run.describe());
  assert!(
    world.sandbox.root().join("scope-env.txt").is_file(),
    "the round did not start its agent: {}",
    run.describe()
  );
}

/// A direction whose scope is active counts as in use, even when no round of it runs: its cache stays, and the round
/// stops below the floor.
#[test]
#[ignore = "integration"]
fn an_active_scope_keeps_its_directions_cache_below_the_floor() {
  let world = World::new();
  let idle = write_target_cache(&world, "decoupling");
  let floor = trim_floor_mib();
  let below = floor - floor / 4;
  let run = run_trim_with(
    &world,
    "20261127T090000Z-1-417",
    &[
      ("FAKE_DF_MIB", format!("{below},{below},{below},{below}")),
      ("FAKE_SCOPE_STATE", "active".to_string()),
    ],
  );
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains(
      "target floor: keeps the cache of decoupling: its scope improve-decoupling.scope is active"
    ),
    "{}",
    run.describe()
  );
  assert!(
    idle.join("debug/deps/libcached.rlib").is_file(),
    "the cache of an active scope went: {}",
    run.describe()
  );
}

/// A direction whose scope state cannot be read counts as in use: its cache stays, and the round stops below the floor.
#[test]
#[ignore = "integration"]
fn an_unreadable_scope_state_keeps_its_directions_cache_below_the_floor() {
  let world = World::new();
  let idle = write_target_cache(&world, "decoupling");
  let floor = trim_floor_mib();
  let below = floor - floor / 4;
  let run = run_trim_with(
    &world,
    "20261127T090000Z-1-419",
    &[
      ("FAKE_DF_MIB", format!("{below},{below},{below},{below}")),
      ("FAKE_SCOPE_STATE", "unreadable".to_string()),
    ],
  );
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains(
      "target floor: keeps the cache of decoupling: the state of its scope improve-decoupling.scope"
    ),
    "{}",
    run.describe()
  );
  assert!(
    idle.join("debug/deps/libcached.rlib").is_file(),
    "the cache of an unreadable scope went: {}",
    run.describe()
  );
}

/// A trim waits for the cache root's lock: a round whose trim starts while another trim holds the lock reads and
/// removes nothing until the holder releases it, and then trims as usual.
#[test]
#[ignore = "integration"]
fn a_round_trim_waits_for_the_target_cache_lock_before_it_reads_or_removes_anything() {
  let world = World::new();
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let lock = cache_root(&world).with_extension("lock");
  let launch_id = "20261127T090000Z-1-418";
  let floor = trim_floor_mib();
  let mut holder = std::process::Command::new("flock")
    .arg("-x")
    .arg(&lock)
    .args(["-c", "sleep 3"])
    .spawn()
    .expect("the lock holder starts");
  // Let the holder take the lock before the round's trim asks for it.
  std::thread::sleep(std::time::Duration::from_millis(500));
  let mut command = in_scope_command(
    &world,
    launch_id,
    TRIM_DIRECTION,
    "claude",
    &[("FAKE_DU_MIB", "1000".to_string()), ("FAKE_DF_MIB", (floor + floor / 4).to_string())],
  );
  let round = std::thread::spawn(move || harness::run(&mut command));
  std::thread::sleep(std::time::Duration::from_secs(1));
  assert!(
    !trim_log(&world, launch_id).exists(),
    "the trim read the cache while another trim held the lock"
  );
  assert!(
    target.join("debug/incremental/session.o").is_file(),
    "the trim removed the cache while the lock was held"
  );
  let released = holder.wait().expect("the lock holder ends");
  assert!(released.success(), "the lock holder failed");
  let run = round.join().expect("the round's thread");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    trim_log(&world, launch_id).is_file(),
    "the trim never read the cache: {}",
    run.describe()
  );
}

/// The trim reads the cache and the free space only after the round's `started` marker, so a signal during the trim
/// ends the round's scope as it does during the round.
#[test]
#[ignore = "integration"]
fn a_round_trims_its_cache_only_after_its_started_marker() {
  let world = World::new();
  let launch_id = "20261127T090000Z-1-414";
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let floor = trim_floor_mib();
  let run = run_trim(
    &world,
    launch_id,
    "131073,100000",
    &format!("{},{}", floor - floor / 4, floor + floor / 4),
  );
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!target.join("debug/incremental").exists(), "{}", run.describe());
  assert!(!target.join("after/debug/incremental").exists(), "{}", run.describe());
  let log = fs::read_to_string(trim_log(&world, launch_id)).expect("the trim's log");
  assert!(log.lines().count() >= 3, "the trim read too little:\n{log}");
  assert!(
    log.lines().all(|line| line.ends_with(" started")),
    "the trim ran before the started marker:\n{log}"
  );
}

/// The agent-reachable `round-cargo.sh` never removes the cache: a `clean` exits 2 before cargo runs, and a build reads
/// neither the cache's size nor the free space, so a cache over its cap and below the floor stays whole.
#[test]
#[ignore = "integration"]
fn the_agent_reachable_round_cargo_never_trims_the_target() {
  let world = World::new();
  let clone = world.remote_home.join("improve").join(TRIM_DIRECTION).join("charlie-bot");
  fs::create_dir_all(&clone).expect("the round clone");
  world.git(&clone, &["init", "-q"]);
  let target = write_target_cache(&world, TRIM_DIRECTION);
  // The stubs record their calls here, so a call that reaches them leaves a count behind.
  let trim_dir = world.sandbox.dir("trim/agent");
  let cargo_log = world.sandbox.root().join("agent-cargo-builds.log");
  let cargo_env = world.sandbox.root().join("agent-cargo-env.txt");
  let helper = harness::repo_root().join("dev/improve/round-cargo.sh");
  let mut env = world.env();
  env.insert("HOME".to_string(), world.remote_home.display().to_string());
  env.insert("IMPROVE_DIRECTION".to_string(), TRIM_DIRECTION.to_string());
  env.insert(
    "PATH".to_string(),
    format!(
      "{}:{}:/usr/local/bin:/usr/bin:/bin",
      world.trim_bin().display(),
      world.remote_home.join(".local/bin").display()
    ),
  );
  env.insert("FAKE_CARGO_LOG".to_string(), cargo_log.display().to_string());
  env.insert("FAKE_CARGO_ENV".to_string(), cargo_env.display().to_string());
  env.insert("FAKE_DU_CALLS".to_string(), trim_dir.join("du-calls").display().to_string());
  env.insert("FAKE_DF_CALLS".to_string(), trim_dir.join("df-calls").display().to_string());
  env.insert("FAKE_TRIM_LOG".to_string(), trim_dir.join("log").display().to_string());
  env.insert(
    "FAKE_STARTED_MARKER".to_string(),
    world.sandbox.root().join("no-marker").display().to_string(),
  );
  env.insert("FAKE_DU_MIB".to_string(), "131073,131073".to_string());
  env.insert("FAKE_DF_MIB".to_string(), "1000".to_string());
  let mut clean = harness::command(&helper, &env);
  clean.current_dir(&clone).arg("clean");
  let refused = harness::run(&mut clean);
  assert_eq!(refused.code, 2, "round-cargo clean did not exit 2: {}", refused.stderr);
  assert!(
    refused.stderr.contains("refuses cargo clean"),
    "round-cargo clean named no reason: {}",
    refused.stderr
  );
  assert!(!cargo_env.exists(), "round-cargo clean started cargo");
  let mut build = harness::command(&helper, &env);
  build.current_dir(&clone).args(["check", "--workspace", "--locked"]);
  let _ = harness::run(&mut build);
  assert!(!trim_dir.join("du-calls").exists(), "a round-cargo call read the cache's size");
  assert!(!trim_dir.join("df-calls").exists(), "a round-cargo call read the free space");
  assert!(
    target.join("debug/incremental/session.o").is_file(),
    "a round-cargo call removed incremental data"
  );
  assert!(
    target.join("after/debug/incremental/session.o").is_file(),
    "a round-cargo call removed incremental data"
  );
  assert!(
    target.join("debug/deps/libcached.rlib").is_file(),
    "a round-cargo call removed the cache"
  );
  assert!(
    target.join("release/deps/libcached.rlib").is_file(),
    "a round-cargo call removed the cache"
  );
  assert!(
    target.join("after/debug/deps/libcached.rlib").is_file(),
    "a round-cargo call removed the cache"
  );
  assert!(cargo_log.is_file(), "the build did not run cargo");
}

/// The round's own clone at `improve/<direction>/charlie-bot` under the remote home, which the scope's trim reads.
fn round_clone(world: &World, direction: &str) -> PathBuf {
  world.remote_home.join("improve").join(direction).join("charlie-bot")
}

/// Writes the build directories of a round's clone, `rust/target` and `web/target` with one file each, and an untracked
/// file beside the clone's source. Returns the two build directories.
fn write_round_build_dirs(clone: &Path) -> (PathBuf, PathBuf) {
  let rust_target = clone.join("rust/target");
  let web_target = clone.join("web/target");
  fs::create_dir_all(rust_target.join("debug/deps")).expect("the clone's rust target");
  fs::create_dir_all(web_target.join("node-test")).expect("the clone's web target");
  fs::write(rust_target.join("debug/deps/libround.rlib"), "round").expect("the rust product");
  fs::write(web_target.join("node-test/junit.xml"), "round").expect("the web report");
  fs::write(clone.join("rust/untracked-note.txt"), "untracked").expect("the untracked file");
  (rust_target, web_target)
}

/// The trim removes the round's clone build directories before it reads the free space, and keeps the clone's source,
/// its untracked file and its git data, and another direction's clone.
#[test]
#[ignore = "integration"]
fn a_round_removes_its_clones_build_directories_before_the_cache_trim_reads_the_free_space() {
  let world = World::new_with_direction(TRIM_DIRECTION);
  let clone = round_clone(&world, TRIM_DIRECTION);
  let (rust_target, web_target) = write_round_build_dirs(&clone);
  let neighbor_clone = world.other_direction_clone(NEIGHBOR_DIRECTION);
  let neighbor_target = neighbor_clone.join("rust/target");
  fs::create_dir_all(&neighbor_target).expect("the neighbour's rust target");
  fs::write(neighbor_target.join("kept.rlib"), "neighbour").expect("the neighbour's product");
  write_target_cache(&world, TRIM_DIRECTION);
  let floor = trim_floor_mib();
  let above = floor + floor / 4;
  let run = run_trim_with(
    &world,
    "20261215T120000Z-1-501",
    &[("FAKE_DU_BY_NAME", "target=1500".to_string()), ("FAKE_DF_MIB", above.to_string())],
  );
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!rust_target.exists(), "{}", run.describe());
  assert!(!web_target.exists(), "{}", run.describe());
  let log = stderr(&run);
  let rust_line = format!("round build directory: removed {} size=1500MiB", rust_target.display());
  let web_line = format!("round build directory: removed {} size=1500MiB", web_target.display());
  let read = log.find("free space before the trim").expect("the trim logs the free space");
  assert!(
    log.find(&rust_line).is_some_and(|at| at < read)
      && log.find(&web_line).is_some_and(|at| at < read),
    "the build directories were not removed before the free space was read:\n{log}"
  );
  assert!(clone.join("rust/untracked-note.txt").is_file(), "{}", run.describe());
  assert!(clone.join("dev/improve/target-cache.sh").is_file(), "{}", run.describe());
  assert!(clone.join(".git").exists(), "{}", run.describe());
  assert!(neighbor_target.join("kept.rlib").is_file(), "{}", run.describe());
  assert!(
    world.sandbox.root().join("scope-env.txt").is_file(),
    "the round did not start its agent: {}",
    run.describe()
  );
}

/// Below the floor, with a projection that stays below it, the trim still removes the round's clone build directories,
/// and then the round stops before any build without removing a cache.
#[test]
#[ignore = "integration"]
fn a_round_below_the_floor_removes_its_build_directories_and_stops_without_a_cache_removal() {
  let world = World::new_with_direction(TRIM_DIRECTION);
  let clone = round_clone(&world, TRIM_DIRECTION);
  let (rust_target, web_target) = write_round_build_dirs(&clone);
  let target = write_target_cache(&world, TRIM_DIRECTION);
  let run = run_trim_with(
    &world,
    "20261215T120000Z-1-502",
    &[("FAKE_DU_BY_NAME", "target=1500".to_string()), ("FAKE_DF_MIB", "1000".to_string())],
  );
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stderr(&run).contains("the round stops before any build and removes no cache"),
    "{}",
    run.describe()
  );
  assert!(!rust_target.exists(), "{}", run.describe());
  assert!(!web_target.exists(), "{}", run.describe());
  assert!(target.join("debug/incremental/session.o").is_file(), "{}", run.describe());
  assert!(target.join("debug/deps/libcached.rlib").is_file(), "{}", run.describe());
}

/// A launch beside a live round of its own direction exits 5 before its scope starts, so the trim never runs and the
/// live round's clone keeps its build directories.
#[test]
#[ignore = "integration"]
fn a_launch_beside_a_live_round_of_its_direction_keeps_the_clones_build_directories() {
  let world = World::new_with_direction(TRIM_DIRECTION);
  let clone = round_clone(&world, TRIM_DIRECTION);
  let (rust_target, web_target) = write_round_build_dirs(&clone);
  let mut leader = spawn_live_round(&world, TRIM_DIRECTION);
  let live_run = world.run(&world.env());
  stop_live_round(&mut leader);
  assert_eq!(live_run.code, 5, "{}", live_run.describe());
  assert!(stderr(&live_run).contains("the previous round still runs"), "{}", live_run.describe());
  assert!(!stderr(&live_run).contains("round build directory"), "{}", live_run.describe());
  assert!(rust_target.join("debug/deps/libround.rlib").is_file(), "{}", live_run.describe());
  assert!(web_target.join("node-test/junit.xml").is_file(), "{}", live_run.describe());
}
