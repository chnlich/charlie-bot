# The kit's source closure: the check that every file an exported script sources is in the export. A kit that
# dev/improve/commit-bin.sh exports runs with nothing of the checkout around it, so a source that reaches a file the
# export lacks fails at the round's first side. scripts/release/trial.sh failed that way when it began to source
# scripts/home-paths.sh, which the export did not hold.
#
#   kit_missing_sources <export dir> <repo root>   print each failing source; return 1 when there is one, else 0
#
# The check reads each shell script of the export (a name ending in .sh or .bash, or a first line with a sh or bash
# shebang) and follows each source or dot command whose path it can place:
#   - a path that starts at the script's own directory: "$(dirname -- "${BASH_SOURCE[0]}")", "$(dirname -- "$0")" or
#     "${BASH_SOURCE[0]%/*}";
#   - a path that starts at a variable that the script assigns above the line from such a path, as
#     VAR=$(cd -- "<path>" && pwd) or VAR=<path>;
#   - an absolute path inside <repo root>.
# A path that starts at a value the script takes at run time, such as an argument, the environment, a git toplevel or a
# launch directory, names no path in the repository, so the check does not follow it. A followed path must be a file
# inside the export. A path with a run-time part after its base cannot be placed, and the check fails on it.
#
# The body of a heredoc is data, not a command, so the check skips it, from the line after the one that opens it to the
# line that holds only the end word. A heredoc whose end word never comes is a failure: it would hide the rest of its
# script, so the check does not pass the script over it.
#
# Each failure is one line, <script>:<line>: <reason>: <source line>, with the script relative to the export. Sourced,
# not run: this file defines functions and runs nothing.

_KIT_SOURCE_RE='(^|&&|\|\||;|then|do|else|\{|\()[[:space:]]*(source|\.)[[:space:]]+(.*)$'
_KIT_ASSIGN_RE='^(export[[:space:]]+|readonly[[:space:]]+|local[[:space:]]+)?([A-Za-z_][A-Za-z0-9_]*)=(.*)$'
_KIT_CD_RE='^"?\$\(cd[[:space:]]+(--[[:space:]]+)?"(.*)"[[:space:]]+&&[[:space:]]+pwd([[:space:]]+-P)?\)"?$'
_KIT_DIRNAME_RE='^\$\(dirname([[:space:]]+--)?[[:space:]]+"?(\$\{BASH_SOURCE\[0\]\}|\$0)"?\)(.*)$'
_KIT_SELF_PARAM_RE='^\$\{BASH_SOURCE\[0\]%/\*\}(.*)$'
_KIT_HEREDOC_RE='(^|[^<])<<-?[[:space:]]*["'"'"']?([A-Za-z_][A-Za-z0-9_]*)'
_KIT_BRACED_VAR_RE='^\$\{([A-Za-z_][A-Za-z0-9_]*)\}(.*)$'
_KIT_PLAIN_VAR_RE='^\$([A-Za-z_][A-Za-z0-9_]*)(.*)$'

# kit_missing_sources <export dir> <repo root>: check each shell script of the export, in path order.
kit_missing_sources() {
  local export_dir repo_root script failed=0
  export_dir=$(realpath -e -- "$1")
  repo_root=$(realpath -e -- "$2")
  while IFS= read -r -d '' script; do
    _kit_check_script "$export_dir" "$repo_root" "$script" || failed=1
  done < <(_kit_shell_scripts "$export_dir")
  return "$failed"
}

# _kit_shell_scripts <export dir>: print each shell script of the export, NUL-terminated.
_kit_shell_scripts() {
  local file first_line
  while IFS= read -r -d '' file; do
    case $file in
      *.sh | *.bash)
        printf '%s\0' "$file"
        continue
        ;;
    esac
    # A file that does not start with #! is not a script, and a binary file never reads as one line of text.
    if [[ $(head -c 2 -- "$file") != '#!' ]]; then
      continue
    fi
    first_line=$(head -n 1 -- "$file" | tr -d '\000')
    if [[ $first_line =~ ^#![[:space:]]*(/usr/bin/env[[:space:]]+|/[^[:space:]]*/)?(ba|z|da)?sh([[:space:]]|$) ]]; then
      printf '%s\0' "$file"
    fi
  done < <(find "$1" -type f -print0 | sort -z)
}

# _kit_check_script <export dir> <repo root> <script>: print each failing source of one script and return 1
# when there is any. _kit_place reads the locals placed and repo, so both are declared here.
_kit_check_script() {
  local export_dir=$1 repo=$2 script=$3 script_dir line line_no=0 text word path
  local heredoc_end= heredoc_line= heredoc_text=
  local -A placed=()
  script_dir=$(dirname -- "$script")
  local failed=0
  while IFS= read -r line || [[ -n $line ]]; do
    line_no=$((line_no + 1))
    text=${line#"${line%%[![:space:]]*}"}
    if [[ -n $heredoc_end ]]; then
      if [[ $text == "$heredoc_end" ]]; then
        heredoc_end=
      fi
      continue
    fi
    if [[ $text == \#* ]]; then
      continue
    fi
    if [[ $text =~ $_KIT_HEREDOC_RE ]]; then
      heredoc_end=${BASH_REMATCH[2]}
      heredoc_line=$line_no
      heredoc_text=$text
    fi
    if [[ $text =~ $_KIT_ASSIGN_RE ]]; then
      _kit_assign "$script_dir" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}"
      continue
    fi
    [[ $text =~ $_KIT_SOURCE_RE ]] || continue
    _kit_first_word "${BASH_REMATCH[3]}"
    word=$_kit_word
    case $word in
      \"* | \'* | \$* | /* | *.sh | *.bash) ;;
      *) continue ;;
    esac
    _kit_place "$script_dir" "$word"
    case $_kit_result in
      R) ;;
      U:*)
        _kit_report "$export_dir" "$script" "$line_no" "$text" "${_kit_result#U:}"
        failed=1
        ;;
      P:*)
        path=${_kit_result#P:}
        if [[ $path != "$export_dir"/* ]]; then
          _kit_report "$export_dir" "$script" "$line_no" "$text" "the file is outside the export: $path"
          failed=1
        elif [[ ! -f $path ]]; then
          _kit_report "$export_dir" "$script" "$line_no" "$text" "the export lacks the file ${path#"$export_dir"/}"
          failed=1
        fi
        ;;
    esac
  done < "$script" || return 1
  if [[ -n $heredoc_end ]]; then
    _kit_report "$export_dir" "$script" "$heredoc_line" "$heredoc_text" \
      "the heredoc is not closed by a line $heredoc_end"
    failed=1
  fi
  return "$failed"
}

# _kit_assign <script dir> <name> <right-hand side>: record what the variable names, in placed. A variable that takes a
# run-time value is R; a variable that names a path is P:<path>; one that names a path the check cannot place is U.
_kit_assign() {
  local dir=$1 name=$2 rhs=$3 inner
  if [[ $rhs =~ $_KIT_CD_RE ]]; then
    inner=${BASH_REMATCH[2]}
    _kit_place "$dir" "$inner"
  else
    _kit_place "$dir" "$rhs"
  fi
  placed[$name]=$_kit_result
}

# _kit_place <script dir> <word>: set _kit_result to R when the word names no path in the repository, P:<path> when it
# names a path to follow, and U:<reason> when it names a path the check cannot place. Reads placed and repo.
_kit_place() {
  local dir=$1 word=$2 base rest name path
  if [[ $word == \"*\" || $word == \'*\' ]]; then
    word=${word:1:${#word}-2}
  fi
  if [[ $word =~ $_KIT_DIRNAME_RE ]]; then
    base=$dir
    rest=${BASH_REMATCH[3]}
  elif [[ $word =~ $_KIT_SELF_PARAM_RE ]]; then
    base=$dir
    rest=${BASH_REMATCH[1]}
  elif [[ $word =~ $_KIT_BRACED_VAR_RE || $word =~ $_KIT_PLAIN_VAR_RE ]]; then
    name=${BASH_REMATCH[1]}
    rest=${BASH_REMATCH[2]}
    case ${placed[$name]-R} in
      P:*) base=${placed[$name]#P:} ;;
      U:*)
        _kit_result=${placed[$name]}
        return 0
        ;;
      *)
        _kit_result=R
        return 0
        ;;
    esac
  elif [[ $word == /* ]]; then
    if [[ $word == *\$* ]]; then
      _kit_result="U:an absolute path with a run-time part"
      return 0
    fi
    path=$(realpath -m -- "$word")
    if [[ $path == "$repo"/* ]]; then
      _kit_result="P:$path"
    else
      _kit_result=R
    fi
    return 0
  else
    _kit_result=R
    return 0
  fi
  if [[ -n $rest && $rest != /* ]]; then
    _kit_result="U:a path with a run-time part after $base"
    return 0
  fi
  if [[ $rest == *'$'* || $rest == *'"'* || $rest == *'`'* ]]; then
    _kit_result="U:a path with a run-time part after $base"
    return 0
  fi
  path=$(realpath -m -- "$base$rest")
  _kit_result="P:$path"
}

# _kit_first_word <text>: set _kit_word to the first shell word of text. A word ends at a blank or at ; & | < > outside
# quotes and outside a $( ) substitution.
_kit_first_word() {
  local text=$1 i c next out= quote=0 sq=0 depth=0
  for (( i = 0; i < ${#text}; i++ )); do
    c=${text:i:1}
    if (( sq )); then
      out+=$c
      if [[ $c == "'" ]]; then
        sq=0
      fi
      continue
    fi
    if (( quote == 0 && depth == 0 )); then
      case $c in
        ' ' | $'\t' | ';' | '&' | '|' | '<' | '>') break ;;
      esac
    fi
    case $c in
      "'")
        if (( quote == 0 )); then
          sq=1
        fi
        out+=$c
        ;;
      '"')
        quote=$(( 1 - quote ))
        out+=$c
        ;;
      '\')
        next=${text:i+1:1}
        out+=$c$next
        i=$((i + 1))
        ;;
      '$')
        next=${text:i+1:1}
        out+=$c
        if [[ $next == '(' ]]; then
          depth=$((depth + 1))
          out+=$next
          i=$((i + 1))
        fi
        ;;
      '(')
        if (( depth > 0 )); then
          depth=$((depth + 1))
        fi
        out+=$c
        ;;
      ')')
        if (( depth > 0 )); then
          depth=$((depth - 1))
        fi
        out+=$c
        ;;
      *) out+=$c ;;
    esac
  done
  _kit_word=$out
}

# _kit_report <export dir> <script> <line> <text> <reason>: print one failure line.
_kit_report() {
  printf '%s:%s: %s: %s\n' "${2#"$1"/}" "$3" "$5" "$4"
}
