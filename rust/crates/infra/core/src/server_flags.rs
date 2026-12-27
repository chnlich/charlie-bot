//! The command-line flags of `charliebot-server` that another program of this workspace passes to it.

/// Loads and checks the configuration, then exits without serving or taking the home writer fence. The release switch
/// runs it before it moves the server to another release.
pub const CHECK_CONFIG_FLAG: &str = "--check-config";

/// The exit code of [`CHECK_CONFIG_FLAG`] when the only faults are credentials and programs that a `config.star` names
/// and this host lacks. A server start goes ahead on these, so `scripts/start-server.sh` and the boot unit
/// (`scripts/systemd/charliebot-boot.service`) go on after this code; every other caller takes it as a refusal. Any
/// other fault exits with another code.
pub const CHECK_CONFIG_LACKING_EXIT: u8 = 4;
