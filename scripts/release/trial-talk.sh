# The ENABLE_TRIAL_TALK switch of a serve trial; trial.sh sources this file and keeps only the calls. At 1 with
# --seed-home the trial's config.yaml gets a synthetic voice.talk block — a synthetic-live model and a
# synthetic-speech speech model, an https endpoint under the reserved .invalid domain, use_relay as the live default
# has it, a trial_talk.api_key credential whose synthetic value the trial's own credentials.yaml holds, and the
# seed's first cron-bound session, else its first — so the Talk entries show and the Talk page opens with no reach to
# an outside service. Any other value, and 1 without --seed-home, refuses the run in its preflight. Unset or 0 leaves
# config.yaml and credentials.yaml byte-identical. Every value is a constant of this file: nothing comes from the
# live config or the live credentials.

readonly TRIAL_TALK_MODEL=synthetic-live
readonly TRIAL_TALK_SPEECH_MODEL=synthetic-speech
readonly TRIAL_TALK_ENDPOINT=https://trial-talk.invalid/v1beta
readonly TRIAL_TALK_CREDENTIAL=trial_talk.api_key
readonly TRIAL_TALK_KEY=synthetic-trial-talk-key

# trial_talk_check: refuse a value other than 0 or 1, and 1 without --seed-home, before anything starts.
trial_talk_check() {
  if [[ $ENABLE_TRIAL_TALK != 0 && $ENABLE_TRIAL_TALK != 1 ]]; then
    preflight_fail "ENABLE_TRIAL_TALK is 0 or 1, not $ENABLE_TRIAL_TALK"
  fi
  if (( ENABLE_TRIAL_TALK == 1 )) && [[ -z $SEED_HOME ]]; then
    preflight_fail 'ENABLE_TRIAL_TALK=1 writes the trial config a voice.talk block for --seed-home, so it takes --seed-home <dir>'
  fi
}

# trial_talk_session: at 1 resolve TALK_SESSION, the session the block names — the seed's first cron-bound session,
# else its first — while the preflight still refuses before anything starts. Its directory is one the seed copy places
# in the trial's sessions.
trial_talk_session() {
  (( ENABLE_TRIAL_TALK == 1 )) || return 0
  TALK_SESSION=$(jq -r '.cron_tasks[0].session_id // .sessions[0].id // empty' "$SEED_HOME/manifest.json") \
    || preflight_fail "the seed manifest of --seed-home reads for the talk session: $SEED_HOME/manifest.json"
  if [[ -z $TALK_SESSION || ! -d $SEED_HOME/$TALK_SESSION ]]; then
    preflight_fail "the seed manifest of --seed-home names no session the seed holds for voice.talk.session: $SEED_HOME/manifest.json"
  fi
}

# trial_talk_credentials FILE: at 1 append the trial_talk section that voice.talk.credential names to the trial's
# credentials file.
trial_talk_credentials() {
  (( ENABLE_TRIAL_TALK == 1 )) || return 0
  printf '%s:\n  api_key: %s\n' "${TRIAL_TALK_CREDENTIAL%%.*}" "$TRIAL_TALK_KEY" >>"$1"
}

# trial_talk_config FILE: at 1 append the synthetic voice.talk block to the trial's config file.
trial_talk_config() {
  (( ENABLE_TRIAL_TALK == 1 )) || return 0
  cat >>"$1" <<EOF
voice:
  talk:
    model: $TRIAL_TALK_MODEL
    endpoint: $TRIAL_TALK_ENDPOINT
    credential: $TRIAL_TALK_CREDENTIAL
    use_relay: true
    session: $TALK_SESSION
    speech_model: $TRIAL_TALK_SPEECH_MODEL
EOF
}
