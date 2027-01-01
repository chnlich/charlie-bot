# charliebot-core

The foundation of the server and the CLI: the profile home, configuration, credentials, log lines, run tokens and the
types that crates share. The event names that crates agree on live here, and so do shared environment
variable names (see "Development rules" in [the Rust guide](../../../README.md)).

- `repo_root::RepoRoot` is the validated checkout that `CHARLIEBOT_REPO_ROOT` names. The server loads it at startup and
  shares it, so code that runs after startup takes the value rather than reading the variable again.
- `git` holds the git runs the crates share. `output_bounded` and `output_within` kill git together with the helpers it
  started when the time is up, so a silent remote leaves none waiting ([git.rs](src/git.rs)).
