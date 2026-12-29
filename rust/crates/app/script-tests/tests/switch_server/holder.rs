//! The switch keeps the port open between the two servers (scripts/switch/holder.sh), and goes on as before when no
//! holder can listen.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::world::World;

/// A switch to `new_sha` under a client that connects every 50 ms. Returns the switch's report and how many
/// connections the port refused.
fn switch_under_a_client(world: &World) -> (String, usize) {
  let port = world.port;
  let stop = Arc::new(AtomicBool::new(false));
  let client = thread::spawn({
    let stop = Arc::clone(&stop);
    move || {
      let mut refused = 0;
      while !stop.load(Ordering::SeqCst) {
        let connected = TcpStream::connect(("127.0.0.1", port));
        refused +=
          usize::from(connected.is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused));
        thread::sleep(Duration::from_millis(50));
      }
      refused
    }
  });
  let new_sha = world.new_sha.clone();
  let run = world.switch(&["rust", &new_sha]);
  stop.store(true, Ordering::SeqCst);
  let refused = client.join().expect("the client");
  let report = world.report(&run);
  assert_eq!(run.code, 0, "{report}");
  (report, refused)
}

#[test]
#[ignore = "integration"]
fn test_a_switch_whose_holder_cannot_listen_restarts_as_before() {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  // A directory at the holder's socket path keeps the holder from starting.
  std::fs::create_dir_all(world.home.join("state/listener_handoff.sock")).expect("the directory");

  let (report, refused) = switch_under_a_client(&world);

  assert!(
    report.contains("listener handoff: not used, the new server binds the port itself"),
    "{report}"
  );
  assert!(refused > 0, "{report}");
}

/// The tests that an improve round's write boundary refuses (`rust/.config/nextest.toml`).
mod boundary_refused {
  use super::*;

  #[test]
  #[ignore = "integration"]
  fn test_a_switch_refuses_no_connection_while_the_server_restarts() {
    let world = World::new();
    let pane = world.start_pane();
    world.start_server(&pane);

    let (report, refused) = switch_under_a_client(&world);

    assert_eq!(refused, 0, "{report}");
    assert!(report.contains("the new server serves the socket the holder kept open"), "{report}");
    assert!(!world.home.join("state/listener_handoff.sock").exists(), "{report}");
  }

  #[test]
  #[ignore = "integration"]
  fn a_stalled_boot_releases_the_handed_socket_before_rollback() {
    let mut world = World::new();
    let pane = world.start_pane();
    world.start_server(&pane);
    world.env.insert("CHARLIEBOT_SWITCH_READY_WAIT_S".to_string(), "5".to_string());
    let new_sha = world.new_sha.clone();
    super::super::write_behavior(
      &world.releases.join(&new_sha),
      &[("version_route", serde_json::json!("boot_stops"))],
    );

    let run = world.switch(&["rust", &new_sha]);
    let report = world.report(&run);
    assert_eq!(run.code, 2, "{report}");
    assert!(report.contains("stopping the unready server that took the held socket"), "{report}");
    world.assert_untouched();
  }
}
