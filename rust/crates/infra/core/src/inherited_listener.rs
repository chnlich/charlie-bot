//! The environment switch that hands a listening socket to a CharlieBot process on its stdin.
//!
//! The server reads the switch at startup and serves the socket on its stdin. The release trial's helper and the
//! code-server opener set the switch when they start a process with a socket they bound. The name lives here, so the
//! reader and each setter spell one name.

/// The environment variable that makes the process serve the listening socket on its stdin. Its value `1` turns the
/// switch on, and an unset variable or `0` leaves it off. Any other value stops the server at start.
pub const USE_INHERITED_LISTENER_ENV: &str = "USE_INHERITED_LISTENER";
