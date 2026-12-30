//! Names of systemd executables shared by process-management callers.

/// The binary that starts a transient systemd unit.
pub const RUN_BINARY: &str = "systemd-run";

/// The binary that queries and controls systemd units.
pub const CONTROL_BINARY: &str = "systemctl";
