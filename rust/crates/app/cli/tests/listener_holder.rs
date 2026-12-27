//! The switch's listener holder (`switch-helper hold-listener`) and the launcher's take (`take-listener`).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};

use tempfile::TempDir;

const CHARLIEBOT: &str = env!("CARGO_BIN_EXE_charliebot");

/// A home whose config names a free loopback port.
fn home_with_port() -> (TempDir, u16) {
  let port =
    TcpListener::bind("127.0.0.1:0").expect("a free port").local_addr().expect("addr").port();
  let home = tempfile::tempdir().expect("a home");
  fs::write(
    home.path().join("config.yaml"),
    format!("server:\n  host: 127.0.0.1\n  port: {port}\n"),
  )
  .expect("the config");
  (home, port)
}

/// Starts a holder and returns once it prints its first line, which names how it started.
fn hold(home: &Path, bound_s: &str) -> (Child, BufReader<ChildStdout>, String, PathBuf) {
  let socket = home.join("handoff.sock");
  let mut child = Command::new(CHARLIEBOT)
    .args(["switch-helper", "hold-listener"])
    .arg(home)
    .arg(&socket)
    .arg(bound_s)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("the holder starts");
  let mut out = BufReader::new(child.stdout.take().expect("stdout"));
  let mut line = String::new();
  out.read_line(&mut line).expect("the holder's first line");
  (child, out, line, socket)
}

#[test]
#[ignore = "integration"]
fn a_held_port_waits_is_unnamed_and_passes_to_the_taker() {
  let (home, port) = home_with_port();
  let (mut holder, mut out, line, socket) = hold(home.path(), "30");
  assert!(line.starts_with("holding "), "{line}");

  // A connection made while no server exists is accepted by the kernel and waits.
  let mut client = TcpStream::connect(("127.0.0.1", port)).expect("the held port accepts");
  client.write_all(b"ping").expect("the request");

  // No reader of the port's listeners counts the holder as a server.
  let listed =
    Command::new("ss").args(["-Hltnp", &format!("sport = :{port}")]).output().expect("ss runs");
  let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
  assert!(!listed.is_empty() && !listed.contains("pid="), "{listed}");

  // The taker runs a program with the holder's socket on stdin, which answers the waiting request.
  let program = "import socket,os; s=socket.socket(fileno=0); c,_=s.accept(); c.sendall(c.recv(4)); \
                 print(os.environ['USE_INHERITED_LISTENER'])";
  let taken = Command::new(CHARLIEBOT)
    .args(["switch-helper", "take-listener"])
    .arg(&socket)
    .args(["--", "python3", "-I", "-c", program])
    .env_remove("USE_INHERITED_LISTENER")
    .output()
    .expect("the taker runs");
  assert!(taken.status.success(), "{}", String::from_utf8_lossy(&taken.stderr));
  assert!(String::from_utf8_lossy(&taken.stdout).ends_with("1\n"));
  let mut answer = [0; 4];
  client.read_exact(&mut answer).expect("the answer");
  assert_eq!(&answer, b"ping");

  assert!(holder.wait().expect("the holder ends").success());
  let mut rest = String::new();
  out.read_to_string(&mut rest).expect("the holder's output");
  assert_eq!(rest, "handed over\n");
  // The holder's copy and the taker's program are gone, so the port is closed again.
  TcpStream::connect(("127.0.0.1", port)).expect_err("nothing holds the port");
}

#[test]
#[ignore = "integration"]
fn an_untaken_socket_closes_at_the_bound() {
  let (home, port) = home_with_port();
  let (mut holder, _out, line, socket) = hold(home.path(), "1");
  assert!(line.starts_with("holding "), "{line}");
  assert!(!holder.wait().expect("the holder ends").success());
  assert!(!socket.exists());
  TcpStream::connect(("127.0.0.1", port)).expect_err("the bound closes the port");
}

#[test]
#[ignore = "integration"]
fn a_port_a_server_holds_without_sharing_gives_no_holder() {
  let (home, port) = home_with_port();
  let _old_server = TcpListener::bind(("127.0.0.1", port)).expect("the old server");
  let (mut holder, _out, line, socket) = hold(home.path(), "30");
  assert_eq!(line, "");
  assert!(!holder.wait().expect("the holder ends").success());
  assert!(!socket.exists());
}

#[test]
#[ignore = "integration"]
fn a_home_that_does_not_exist_gets_no_holder() {
  let root = tempfile::tempdir().expect("a root");
  let (mut holder, _out, line, socket) = hold(&root.path().join("absent"), "0");
  assert_eq!(line, "");
  assert_eq!(holder.wait().expect("the holder ends").code(), Some(1));
  assert!(!socket.exists() && fs::read_dir(root.path()).expect("the root").next().is_none());
}

#[test]
#[ignore = "integration"]
fn a_take_with_no_holder_runs_the_program_as_without_one() {
  let home = tempfile::tempdir().expect("a home");
  let run = Command::new(CHARLIEBOT)
    .args(["switch-helper", "take-listener"])
    .arg(home.path().join("handoff.sock"))
    .args(["--", "sh", "-c", "echo \"switch=${USE_INHERITED_LISTENER:-unset}\""])
    .env_remove("USE_INHERITED_LISTENER")
    .output()
    .expect("the taker runs");
  let out = String::from_utf8_lossy(&run.stdout);
  assert!(out.contains("no socket") && out.ends_with("switch=unset\n"), "{out}");
}
