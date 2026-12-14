# The synthetic pages of a trial. This file defines functions only.

# trial_synthetic_rewrap SEED_HOME SESSIONS_DIR WRAP_CLI FRAGMENT_FILE: re-wrap the body of each synthetic page of the
# seed into the trial copy with WRAP_CLI's `artifact wrap`, so the copy's pages carry the template of the trial's own
# checkout. A synthetic page is a seed session's artifacts/<name>.html whose name starts with one of the mock home's
# page genres (explain, debug, sitrep, understanding), or with plan (plan_<slug>.html, and plan<n>_<slug>.html for a
# later lineage, which the wrap takes as the plan genre). Its body is the text between the end of its <body> tag and
# its </body> tag, less the one line feed that assemble_page puts on each side: that text is the fragment that wrap
# takes. The seed is only read. Each re-wrapped page keeps the modification time that the seed copy gave it, so the
# task-tree boot walk compares it with the seed's boot marker as it compares the other pages (trial.sh,
# copy_seed_sessions). A page that cannot be split into its body, a wrap that fails, or a seed with no synthetic page
# fails the trial: the function prints FAIL and CAUSE lines and returns 1, and the caller starts no server.
# FRAGMENT_FILE is a scratch file that holds each fragment in turn. Pages of other names stay as the seed copy has them.
trial_synthetic_rewrap() {
  local seed_home=$1 sessions_dir=$2 wrap_cli=$3 fragment_file=$4
  local page rel name genre page_text rest fragment wrap_error count=0
  for page in "$seed_home"/*/artifacts/*.html; do
    [[ -f $page ]] || continue
    rel=${page#"$seed_home"/}
    name=${page##*/}
    genre=${name%%_*}
    case $genre in
      plan|plan[0-9]*) genre=plan ;;
      explain|debug|sitrep|understanding) ;;
      *) continue ;;
    esac
    page_text=$(<"$page")
    if [[ $page_text != *'<body'* || $page_text != *'</body>'* ]]; then
      printf 'FAIL serve Rewrap: the seed page %s has no <body> or no </body> tag\n' "$rel"
      printf 'CAUSE serve: %s cannot be split into its body\n' "$page"
      return 1
    fi
    rest=${page_text#*<body}
    rest=${rest#*>}
    fragment=${rest%%'</body>'*}
    fragment=${fragment#$'\n'}
    fragment=${fragment%$'\n'}
    printf '%s' "$fragment" >"$fragment_file" || return 1
    if ! wrap_error=$("$wrap_cli" artifact wrap "$fragment_file" --genre "$genre" \
      --output "$sessions_dir/$rel" --no-math 2>&1 >/dev/null); then
      printf 'FAIL serve Rewrap: the page %s did not re-wrap into %s\n' "$rel" "$sessions_dir"
      printf 'CAUSE serve: %s\n' "$(tr '\n' ' ' <<<"$wrap_error")"
      return 1
    fi
    touch -r "$page" "$sessions_dir/$rel" || return 1
    count=$((count + 1))
  done
  if (( count == 0 )); then
    printf 'FAIL serve Rewrap: %s holds no synthetic artifact page\n' "$seed_home"
    printf 'CAUSE serve: --rewrap-synthetic has no page to re-wrap\n'
    return 1
  fi
  printf 'SERVE rewrap synthetic=%s from=%s\n' "$count" "$seed_home"
}
