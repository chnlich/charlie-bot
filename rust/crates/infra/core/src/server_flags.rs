//! The command-line flags of `charliebot-server` that another program of this workspace passes to it.

/// Loads and checks the configuration, then exits without serving or taking the home writer fence. The release switch
/// runs it before it moves the server to another release.
pub const CHECK_CONFIG_FLAG: &str = "--check-config";
