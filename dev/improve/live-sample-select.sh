# The live sample's selection: the sessions whose pages a ux round samples. remote-launch.sh calls live_sample_select
# while it builds a launch, on the agent box, the one host where the session records and the live server are both local.
# The selection reads the records only. With the switch on and a session eligible, it writes live-sample-select.tsv into
# the launch payload: rows of `<session id><TAB><page URL>`. With the switch off it reads nothing and writes nothing.
#
# Eligible: a session whose metadata.json has updated_at within the last 24 hours and whose data/chat_events.jsonl has a
# human message in that window. A human message is an event of type user whose content is a string. The latest one is
# found by a backward read of chat_events.jsonl (256 KiB first, the span doubling while no decision is found), which
# stops at the first human message or at the first event older than the window. A directory without metadata.json is no
# session and is skipped.
#
# Order: by the latest human message, newest first. With N eligible sessions and H the UTC hour of the launch, the round
# samples the positions H mod N and (H+1) mod N (one position when N is 1). Each selected session gives its session page,
# `<server.public_url>/?session=<id>`, and its newest HTML artifact by mtime, `<server.public_url>/absolute_filepath` plus
# the artifact's absolute path with each segment percent-encoded. A session without an HTML artifact gives its session
# page only.
#
# Failure: a root that cannot be listed, a metadata.json that does not parse, a chat_events.jsonl that cannot be read or
# parsed, or a selection that runs past its bound prints the reason, returns 1, and writes no file.
#
# This file defines functions for the scripts that source it, and runs nothing.

source "${BASH_SOURCE[0]%/*}/live-sample.sh"

# The window of eligibility, in seconds.
LIVE_SAMPLE_WINDOW_SECONDS=86400
# The block size of the backward scan of a chat_events.jsonl file.
LIVE_SAMPLE_BLOCK_BYTES=262144
# The bound on the candidate scan, in seconds; a selection that runs past it fails.
LIVE_SAMPLE_SELECT_SECONDS=${LIVE_SAMPLE_SELECT_SECONDS:-60}

# live_sample_check_deadline <deadline SECONDS>: fail if the selection has reached or passed its deadline.
live_sample_check_deadline() {
  if (( SECONDS >= $1 )); then
    printf 'live-sample-select: the selection passed %s seconds\n' "$LIVE_SAMPLE_SELECT_SECONDS" >&2
    return 1
  fi
}

# live_sample_select <payload directory> <sessions root>: write live-sample-select.tsv into the payload when the switch is
# on (empty when no session is eligible so host3 distinguishes an enabled empty selection from a disabled launcher).
# Returns 0 when it writes or when the switch is off.
live_sample_select() {
  local payload=$1 root=$2 status=0 now cutoff hour listing file updated dir id human deadline
  local found='' public_url tsv='' html row pick n metas
  local -a rows=() picks=()
  live_sample_enabled || status=$?
  if (( status == 1 )); then return 0; fi
  if (( status != 0 )); then return 1; fi
  deadline=$(( SECONDS + LIVE_SAMPLE_SELECT_SECONDS ))
  now=${LIVE_SAMPLE_NOW_EPOCH:-$(date +%s)}
  cutoff=$(( now - LIVE_SAMPLE_WINDOW_SECONDS ))
  hour=$(( (now / 3600) % 24 ))
  live_sample_check_deadline "$deadline" || return 1
  metas=$(find "$root" -mindepth 2 -maxdepth 2 -name metadata.json) \
    || { printf 'live-sample-select: cannot read the session records under %s\n' "$root" >&2; return 1; }
  live_sample_check_deadline "$deadline" || return 1
  listing=''
  if [[ -n $metas ]]; then
    listing=$(printf '%s\n' "$metas" | xargs -d '\n' jq -r '
      if .updated_at == null then empty
      else (input_filename) + "\t" + (.updated_at
        | sub("(\\.[0-9]+)?(Z|\\+00:00)$"; "Z") | fromdateiso8601 | tostring)
      end') \
      || { printf 'live-sample-select: cannot parse the session records under %s\n' "$root" >&2; return 1; }
  fi
  if [[ -n $listing ]]; then
    while IFS=$'\t' read -r file updated; do
      live_sample_check_deadline "$deadline" || return 1
      (( updated >= cutoff )) || continue
      dir=${file%/metadata.json}
      id=${dir##*/}
      human=$(live_sample_latest_human "$dir/data/chat_events.jsonl" "$cutoff" "$deadline") || return 1
      if [[ -n $human ]]; then found+="$human"$'\t'"$id"$'\n'; fi
    done <<<"$listing"
  fi
  if [[ -n $found ]]; then
    mapfile -t rows < <(printf '%s' "$found" | sort -t$'\t' -k1,1nr -k2,2)
  fi
  n=${#rows[@]}
  if (( n == 0 )); then
    : >"$payload/live-sample-select.tsv"
    return 0
  fi
  public_url=$(charliebot config get server.public_url) \
    || { printf '%s\n' 'live-sample-select: cannot read server.public_url' >&2; return 1; }
  picks=( $(( hour % n )) )
  if (( n > 1 )); then picks+=( $(( (hour + 1) % n )) ); fi
  for pick in "${picks[@]}"; do
    live_sample_check_deadline "$deadline" || return 1
    row=${rows[pick]}
    id=${row#*$'\t'}
    tsv+="$id"$'\t'"$public_url/?session=$id"$'\n'
    html=$(live_sample_latest_html "$root/$id/artifacts") || return 1
    if [[ -n $html ]]; then
      tsv+="$id"$'\t'"$public_url/absolute_filepath$(live_sample_url_path "$html")"$'\n'
    fi
  done
  live_sample_check_deadline "$deadline" || return 1
  printf '%s' "$tsv" >"$payload/live-sample-select.tsv"
}

# live_sample_latest_human <chat_events.jsonl> <cutoff epoch> [deadline SECONDS]: print the epoch of the latest human
# message when it is inside the window; print nothing when the scan meets an event older than the window first, or finds
# no human message. The scan reads the file backward. Its first read is the last LIVE_SAMPLE_BLOCK_BYTES bytes; a read
# with no decision doubles the span, so each read covers the one before it and the reads stay linear in the distance
# scanned. When deadline is given, checks it before and after each block read inside the loop.
live_sample_latest_human() {
  local file=$1 cutoff=$2 deadline=${3:-} size span n verdict
  [[ -r $file ]] || { printf 'live-sample-select: cannot read %s\n' "$file" >&2; return 1; }
  size=$(stat -c %s -- "$file") \
    || { printf 'live-sample-select: cannot stat %s\n' "$file" >&2; return 1; }
  span=$LIVE_SAMPLE_BLOCK_BYTES
  while (( size > 0 )); do
    if [[ -n $deadline ]]; then live_sample_check_deadline "$deadline" || return 1; fi
    n=$(( span < size ? span : size ))
    verdict=$(live_sample_scan_tail "$file" "$n" "$size" "$cutoff") \
      || { printf 'live-sample-select: cannot read %s\n' "$file" >&2; return 1; }
    if [[ -n $deadline ]]; then live_sample_check_deadline "$deadline" || return 1; fi
    case $verdict in
      '') ;;
      old) return 0 ;;
      *)
        printf '%s\n' "${verdict#human }"
        return 0
        ;;
    esac
    if (( n == size )); then return 0; fi
    span=$(( span * 2 ))
  done
}

# live_sample_scan_tail <file> <bytes> <file size> <cutoff epoch>: print the verdict of the newest decisive line among the
# last <bytes> bytes: `human <epoch>` for a human message inside the window, `old` for the first event outside it, or
# nothing. A span that starts inside a line drops that partial first line; the next, larger span reads it again. tac
# gives the newest line first, and jq stops reading at the first decisive line, so the parse covers only the lines it
# consumes. tac may stop on SIGPIPE when jq exits, so this function runs without pipefail and checks jq's status.
live_sample_scan_tail() {
  local file=$1 bytes=$2 size=$3 cutoff=$4 program
  local -
  set +o pipefail
  program='
    first(inputs | select(length > 0) | fromjson
      | {t: (.timestamp | sub("(\\.[0-9]+)?(Z|\\+00:00)$"; "Z") | fromdateiso8601),
         h: (.type == "user" and (.content | type) == "string")}
      | select(.h or .t < $cutoff))
    | if .t < $cutoff then "old" else "human \(.t)" end'
  if (( bytes < size )); then
    tail -c "$bytes" -- "$file" | tail -n +2 | tac | jq -Rn -r --argjson cutoff "$cutoff" "$program"
  else
    tail -c "$bytes" -- "$file" | tac | jq -Rn -r --argjson cutoff "$cutoff" "$program"
  fi
}

# live_sample_latest_html <artifacts directory>: print the absolute path of the newest .html file by mtime; print nothing
# when the directory is absent or holds no HTML file.
live_sample_latest_html() {
  local dir=$1 listing
  if [[ ! -d $dir ]]; then return 0; fi
  listing=$(find "$dir" -maxdepth 1 -type f -name '*.html' -printf '%T@\t%p\n') \
    || { printf 'live-sample-select: cannot list %s\n' "$dir" >&2; return 1; }
  if [[ -z $listing ]]; then return 0; fi
  printf '%s\n' "$listing" | sort -t$'\t' -k1,1gr | sed -n 1p | cut -f2-
}

# live_sample_url_path <absolute path>: print the path with each segment percent-encoded, slashes kept.
live_sample_url_path() {
  jq -rn --arg path "$1" '$path | split("/") | map(@uri) | join("/")'
}
