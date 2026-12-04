#!/usr/bin/env bash
# Count the sessions the one-time listener conversion would convert in a profile home.
#
# The count reads each session's metadata.json and applies the conversion's rules on its own, without the Rust code:
#
# - A session converts when one thread platform's watermark is set. It must hold exactly one thread origin, the origin
#   of that same platform, and no other platform's watermark may be set.
# - The origin must carry the platform's place keys as strings.
# - No two sessions may name the same place of one platform.
#
# It reads only `sessions/<id>/metadata.json`, the depth the Rust reader reads. The run records under
# `sessions/<id>/launches/<launch>/metadata.json` are not session records and are not read.
#
# It writes nothing. The Rust form `charliebot listeners count-conversion --home <dir>` applies the same rules, and the
# two must print the same number.
#
# It prints the count on stdout and exits 0. A record that breaks a rule or does not parse exits 1 and names it.

set -euo pipefail

if (( $# != 1 )); then
  echo "usage: dev/count-listener-conversion.sh <profile home>" >&2
  exit 2
fi

sessions=$1/sessions
if [[ ! -d $sessions ]]; then
  echo "no sessions directory at $sessions" >&2
  exit 1
fi

# jq program over one metadata record. It yields nothing (not a conversion), one "ERR\t<rule>" line, or one
# "OK\t<platform>\t<place key>\t<session id>" line.
readout='
  def origins: {slack: .slack_origin, discord: .discord_origin, feishu: .feishu_origin};
  def watermarks: {slack: .slack_watermark_ts, discord: .discord_watermark_id, feishu: .feishu_watermark_id};
  def key_fields:
    {slack: ["team_id", "channel_id", "thread_ts"],
     discord: ["guild_id", "parent_channel_id", "thread_id"],
     feishu: ["tenant_key", "chat_id", "root_id"]};
  def other_fields:
    {slack: ["discord_watermark_id", "feishu_watermark_id"],
     discord: ["slack_watermark_ts", "feishu_watermark_id"],
     feishu: ["slack_watermark_ts", "discord_watermark_id"]};
  . as $meta | (watermarks | to_entries | map(select(.value != null)) | length) as $set |
  if $set == 0 then empty
  else (origins | to_entries | map(select(.value != null) | .key)) as $owners |
    if ($owners | length) != 1
    then "ERR\tsession \($meta.id) carries a watermark with \($owners | length) thread origins; expected one"
    else ($owners[0]) as $p |
      ($meta[$p + "_watermark_" + (if $p == "slack" then "ts" else "id" end)]) as $watermark |
      if ($watermark | type) != "string"
      then "ERR\tsession \($meta.id) carries no \($p) watermark"
      else (other_fields[$p] | map(select($meta[.] != null)) | first) as $other |
        if $other
        then "ERR\tsession \($meta.id) carries the \($other) watermark outside its \($p) origin"
        else ($meta[$p + "_origin"]) as $origin |
          if any(key_fields[$p][]; ($origin[.] | type) != "string")
          then "ERR\tsession \($meta.id) origin names no \($p) place"
          else "OK\t\($p)\t\([key_fields[$p][] | $origin[.]] | join("-"))\t\($meta.id)"
          end
        end
      end
    end
  end
'

# One jq process reads each batch of records, so the scan costs one process per batch, not one per record. A batch that
# does not parse is read again one record at a time, which names the record that breaks. The failed batch's partial
# output is discarded, so no record is counted twice.
readout_batch() {  # <records...>: prints their readout lines, or exits 1 naming the first record that breaks
  local meta out
  if out=$(jq -r "$readout" "$@" 2>/dev/null); then
    if [[ -n $out ]]; then printf '%s\n' "$out"; fi
    return 0
  fi
  for meta in "$@"; do
    out=$(jq -r "$readout" "$meta") || {
      echo "the record $meta does not parse" >&2
      exit 1
    }
    if [[ -n $out ]]; then printf '%s\n' "$out"; fi
  done
}

lines=$(mktemp)
trap 'rm -f "$lines"' EXIT
mapfile -d '' -t metas < <(find "$sessions" -mindepth 2 -maxdepth 2 -name metadata.json -type f -print0 | sort -z)
batch=1000
for ((start = 0; start < ${#metas[@]}; start += batch)); do
  readout_batch "${metas[@]:start:batch}" >> "$lines"
done

count=0
declare -A holders=()
while IFS=$'\t' read -r kind a b c; do
  if [[ $kind == ERR ]]; then
    echo "$a" >&2
    exit 1
  fi
  platform=$a key=$b session=$c
  holder=${holders["$platform/$key"]-}
  if [[ -n $holder ]]; then
    echo "sessions $holder and $session listen to the same $platform place $key" >&2
    exit 1
  fi
  holders["$platform/$key"]=$session
  count=$((count + 1))
done < "$lines"

echo "$count"
