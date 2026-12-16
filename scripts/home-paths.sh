# Host paths for the installed release and profile data. Scripts source this file to share one shell derivation.
#
#   CHARLIEBOT_PROFILE_HOME      the profile home
#   CHARLIEBOT_RELEASES_HOME     $HOME/tools/charliebot-releases
#   CHARLIEBOT_RELEASE_LOG_HOME  $CHARLIEBOT_HOME/logs/release
#   CHARLIEBOT_RELEASE_LOCK_HOME $CHARLIEBOT_HOME/run/release.lock
#   CHARLIEBOT_PUBLISH_HOME      $CHARLIEBOT_HOME/publish
#   CHARLIEBOT_REMOTE_RUNS_HOME  $CHARLIEBOT_HOME/remote-runs
#
# A process may use the existing CHARLIEBOT_RELEASES_DIR, CHARLIEBOT_RELEASE_LOG_DIR, or
# CHARLIEBOT_RELEASE_LOCK variables to name the same path for that run.

CHARLIEBOT_PROFILE_HOME="${CHARLIEBOT_HOME:-$HOME/.charliebot}"
CHARLIEBOT_RELEASES_HOME="$HOME/tools/charliebot-releases"
CHARLIEBOT_RELEASE_LOG_HOME="$CHARLIEBOT_PROFILE_HOME/logs/release"
CHARLIEBOT_RELEASE_LOCK_HOME="$CHARLIEBOT_PROFILE_HOME/run/release.lock"
CHARLIEBOT_PUBLISH_HOME="$CHARLIEBOT_PROFILE_HOME/publish"
CHARLIEBOT_REMOTE_RUNS_HOME="$CHARLIEBOT_PROFILE_HOME/remote-runs"
