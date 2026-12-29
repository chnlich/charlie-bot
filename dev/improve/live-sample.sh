#!/usr/bin/env bash
# The ux round's live read-only sample: captures the live session pages that the launch selected, at each window size,
# through the read guard (live-read-guard.mjs, used by live-sample.mjs).
#
#   dev/improve/live-sample.sh <round evidence directory>
#
# The switch is ENABLE_LIVE_SAMPLE, default 0. At 0 with no launch selection, the script prints 「线上样本：关闭」 and
# exits 0, and nothing is read. At 0 with a launch selection present (launcher 1, host3 0), it cleans any forwarded key
# file and writes 「线上样本未取：host3 开关为 0」 to stderr. At 1 it samples; any other value fails.
#
# The access key comes from LIVE_SAMPLE_KEY_FILE, which holds the current access token only. On the launcher,
# live_sample_forward_key deletes local residue, writes it via `charliebot switch-helper home-helper access-key`, sends
# it on ssh stdin to the same host3 path with mode 0600, and deletes the local copy at once. On host3, live_sample_main
# reads it, deletes the file, and passes the key to node in the environment only. A missing or empty key file fails the
# sample with 「线上样本未取：无密钥」.
#
# The selection is the round's launch file live-sample-select.tsv under IMPROVE_LAUNCH_DIR. An absent file while host3
# switch is 1 fails closed with 「线上样本未取：启动端未选样」; an empty file passes with 「没有可取的会话」.
#
# The captures and live-sample.tsv go to <round evidence directory>/live-sample/. Nothing here writes to the live server.
#
# This file defines functions for the scripts that source it. Run directly, it samples.

LIVE_SAMPLE_KEY_FILE=${LIVE_SAMPLE_KEY_FILE:-/tmp/charliebot-live-sample/access-key}
LIVE_SAMPLE_PROFILE_DIR=${LIVE_SAMPLE_PROFILE_DIR:-/tmp/charliebot-live-sample/profile}

# live_sample_enabled: return 0 when ENABLE_LIVE_SAMPLE is 1, 1 when it is 0, and 2 after naming any other value.
live_sample_enabled() {
  case ${ENABLE_LIVE_SAMPLE:-0} in
    1) return 0 ;;
    0) return 1 ;;
    *)
      printf 'live-sample: ENABLE_LIVE_SAMPLE must be 0 or 1, not %s\n' "$ENABLE_LIVE_SAMPLE" >&2
      return 2
      ;;
  esac
}

# live_sample_forward_key <remote host> <profile home> <failure dir> <ssh cmd...>: when ENABLE_LIVE_SAMPLE is 1,
# remove any local key residue, write the current access token through `charliebot switch-helper home-helper access-key`,
# forward it over ssh stdin to the same path with mode 0600, and delete the local copy at once. Fails closed on any
# error and never prints the key. Returns 255 when ssh exits 255.
live_sample_forward_key() {
  local remote_host=$1 profile_home=$2 failure_dir=$3
  shift 3
  local -a ssh_cmd=("$@")
  local status=0 key_file=${LIVE_SAMPLE_KEY_FILE:-/tmp/charliebot-live-sample/access-key}
  local key_dir remote_cmd helper_err ssh_status=0 ssh_output=''
  live_sample_enabled || status=$?
  if (( status == 1 )); then return 0; fi
  if (( status != 0 )); then return 1; fi
  # The key goes to another host's disk, which a referenced key must not.
  if [[ -f $profile_home/credentials.yaml ]]; then
    local reference
    source "$(dirname -- "${BASH_SOURCE[0]}")/../../scripts/release/credential-ref.sh"
    reference=$(credential_reference "$profile_home/credentials.yaml" charliebot access_key) || return 1
    if [[ -n $reference ]]; then
      printf 'live-sample: %s\n' "$(credential_copy_refusal charliebot access_key "$reference")" >&2
      return 1
    fi
  fi
  key_dir=${key_file%/*}
  rm -f -- "$key_file" \
    || { printf 'live-sample: cannot remove local key residue %s\n' "$key_file" >&2; return 1; }
  mkdir -p -m 700 -- "$key_dir" \
    || { printf 'live-sample: cannot create key directory %s\n' "$key_dir" >&2; return 1; }
  if ! helper_err=$(CHARLIEBOT_HOME="$profile_home" charliebot switch-helper home-helper access-key "$profile_home" "$key_file" 2>&1); then
    rm -f -- "$key_file"
    printf 'live-sample: cannot read access key from switch-helper: %s\n' "${helper_err:-exit status non-zero}" >&2
    return 1
  fi
  if [[ ! -s $key_file ]]; then
    rm -f -- "$key_file"
    printf 'live-sample: switch-helper wrote an empty access key file: %s\n' "$key_file" >&2
    return 1
  fi
  printf -v remote_cmd \
    'umask 077 && mkdir -p -- %q && chmod 700 -- %q && rm -f -- %q && cat > %q && chmod 600 -- %q' \
    "$key_dir" "$key_dir" "$key_file" "$key_file" "$key_file"
  "${ssh_cmd[@]}" "$remote_host" "$remote_cmd" <"$key_file" 3>&- 2>"$failure_dir/live-sample-key.err" || ssh_status=$?
  rm -f -- "$key_file"
  if (( ssh_status != 0 )); then
    [[ -s $failure_dir/live-sample-key.err ]] && ssh_output=$(<"$failure_dir/live-sample-key.err")
    if (( ssh_status == 255 )); then
      return 255
    fi
    printf 'live-sample: cannot forward access key to %s (exit %s): %s\n' \
      "$remote_host" "$ssh_status" "${ssh_output:-no output}" >&2
    return 1
  fi
}

# live_sample_main <round evidence directory>: the sample of one round. Returns the status of the step that fails.
live_sample_main() {
  local evidence=${1:?'usage: live-sample.sh <round evidence directory>'}
  local dir status=0 key='' selection=''
  local key_file=${LIVE_SAMPLE_KEY_FILE:-/tmp/charliebot-live-sample/access-key}
  local profile_dir=${LIVE_SAMPLE_PROFILE_DIR:-/tmp/charliebot-live-sample/profile}
  dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
  if [[ -n ${IMPROVE_LAUNCH_DIR:-} ]]; then
    selection="$IMPROVE_LAUNCH_DIR/live-sample-select.tsv"
  fi
  live_sample_enabled || status=$?
  if (( status == 1 )); then
    if [[ -n $selection && -e $selection ]]; then
      rm -f -- "$key_file"
      printf '%s\n' '线上样本未取：host3 开关为 0' >&2
      return 0
    fi
    printf '%s\n' '线上样本：关闭'
    return 0
  fi
  if (( status != 0 )); then return 1; fi
  rm -rf -- "$profile_dir"
  if [[ -z $selection ]]; then
    rm -f -- "$key_file"
    printf '%s\n' 'the live sample needs the round launch directory' >&2
    return 1
  fi
  if [[ ! -e $selection ]]; then
    rm -f -- "$key_file"
    printf '%s\n' '线上样本未取：启动端未选样' >&2
    return 1
  fi
  if [[ -f $key_file ]]; then
    key=$(<"$key_file")
    rm -f -- "$key_file"
  fi
  if [[ -z $key ]]; then
    printf '%s\n' '线上样本未取：无密钥' >&2
    return 1
  fi
  if [[ ! -s $selection ]]; then
    printf '%s\n' '没有可取的会话'
    return 0
  fi
  LIVE_SAMPLE_ACCESS_KEY=$key LIVE_SAMPLE_PROFILE_DIR=$profile_dir \
    node "$dir/live-sample.mjs" "$selection" "$evidence/live-sample" || return $?
  printf '%s\n' "线上样本：已取，见 $evidence/live-sample"
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  set -euo pipefail
  live_sample_main "$@"
fi
