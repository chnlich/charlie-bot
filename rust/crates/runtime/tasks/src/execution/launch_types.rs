/// The launch result visible to sequence callers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchSettlement {
  /// The durable terminal outcome when the run executed.
  pub outcome: Option<String>,
  /// The reason a launch was withheld before a process started.
  pub withheld: Option<String>,
}
