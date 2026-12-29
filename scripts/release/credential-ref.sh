# shellcheck shell=bash
# For the tools that copy a credential into another home or to another host: a 1Password reference stays where the
# server can fetch it, and its value is never written to a disk. A tool that would copy a referenced entry stops.

# credential_reference FILE SECTION KEY: the op:// reference that FILE writes for KEY of SECTION, nothing when the
# entry is raw or absent. It reads the block and the flow form of a section, and no value of a raw entry is printed.
credential_reference() {
  awk -v section="$2:" -v entry="(^|[ \t{,])$3:[ \t]*[\"']?op://" '
    /^[^ \t#]/ { inside = (index($0, section) == 1) }
    inside && $0 !~ /^[ \t]*#/ && match($0, entry) {
      rest = substr($0, RSTART)
      rest = substr(rest, index(rest, "op://"))
      sub(/["'\'',}].*$/, "", rest)
      sub(/[ \t]+#.*$/, "", rest)
      print rest
      exit
    }
  ' "$1"
}

# credential_copy_refusal SECTION KEY REFERENCE: the line a tool stops with.
credential_copy_refusal() {
  printf 'credentials.%s.%s is a 1Password reference (%s): this tool copies the value to another home, which would write a fetched value to a disk. It runs only with a raw value there.' \
    "$1" "$2" "$3"
}
