#!/usr/bin/env bash
# Verify a ux driver directory against its MANIFEST.sha256. Read-only: it writes nothing.
#
#   dev/improve/driver-manifest-check.sh <dir>
#
# It passes when every line of <dir>/MANIFEST.sha256 checks OK under `sha256sum -c`, the .mjs files in <dir> are
# exactly the .mjs files that the MANIFEST lists, and every relative import (`./` or `../`) in a .mjs file of <dir>
# names a file that exists, so each driver can load its imports. It prints one line on stderr per failing file or
# missing import, then exits 1; on success it prints `<OK entries>/<entries>` on stdout and exits 0. A usage error
# exits 2.
#
# The round's first step and the install's preflight and post-install check run it on host3, against
# ~/improve/ux/drivers and the staged batches under ~/improve/ux/.
set -uo pipefail

if [[ $# -ne 1 ]]; then
  echo "usage: driver-manifest-check.sh <dir>" >&2
  exit 2
fi
dir=$1
manifest="$dir/MANIFEST.sha256"
if [[ ! -f $manifest ]]; then
  printf 'driver-manifest-check: %s has no MANIFEST.sha256\n' "$dir" >&2
  exit 1
fi

failures=0
fail() {
  printf 'driver-manifest-check: %s\n' "$*" >&2
  failures=$((failures + 1))
}

# Every listed file must check OK. sha256sum prints one line per file; each line that does not end in ": OK" names a
# failing file, or the summary that sha256sum prints for them.
sums=$(cd -- "$dir" && sha256sum -c -- MANIFEST.sha256 2>&1)
sums_rc=$?
if (( sums_rc != 0 )); then
  while IFS= read -r line; do
    [[ $line == *': OK' ]] || fail "$line"
  done <<<"$sums"
fi
entries=$(grep -c . "$manifest")
ok_entries=$(grep -c ': OK$' <<<"$sums")

# The .mjs files on disk and in the MANIFEST must be the same set.
mapfile -t listed < <(sed -E 's/^[0-9a-fA-F]+ [ *]//' "$manifest" | grep -E '\.mjs$' | sort)
mapfile -t present < <(cd -- "$dir" && for f in *.mjs; do [[ -f $f ]] && printf '%s\n' "$f"; done | sort)
declare -A listed_set=()
for name in "${listed[@]}"; do listed_set[$name]=1; done
declare -A present_set=()
for name in "${present[@]}"; do present_set[$name]=1; done
for name in "${listed[@]}"; do
  [[ -n ${present_set[$name]:-} ]] || fail "$name: listed in MANIFEST.sha256 but missing from $dir"
done
for name in "${present[@]}"; do
  [[ -n ${listed_set[$name]:-} ]] || fail "$name: in $dir but not listed in MANIFEST.sha256"
done

# Every relative import of a .mjs file must name an existing file, or the driver cannot load. The scan is Perl:
# the repository's language guard keeps Python out of its scripts, and host3's login shell has no Node.js. Perl with
# its core modules is on host3 and the build hosts. The scan reads files and writes nothing; it prints one line per
# missing import.
imports=$(perl - "$dir" "${present[@]}" <<'PERL'
use strict;
use warnings;
use Encode qw(decode FB_DEFAULT);

binmode STDOUT, ':encoding(UTF-8)';

my ($directory, @names) = @ARGV;
my $regex_after_punct = '(,=:[!&|?{};+-*%<>~^';
my %regex_after_word = map { $_ => 1 } qw(
  await case delete do else in instanceof new of return throw typeof void yield
);

sub regex_may_start {
  my ($previous) = @_;
  return 1 unless @$previous;

  my $last = $previous->[-1];
  my $first = substr($last, 0, 1);
  return 0 if $first eq "'" || $first eq '"' || $first eq chr(96);
  if ($first =~ /[\p{L}\p{N}_\$]/u) {
    return exists $regex_after_word{$last};
  }
  return index($regex_after_punct, $last) >= 0;
}

sub relative_specs {
  my ($source) = @_;
  my (@specs, @previous);
  pos($source) = 0;

  while ((pos($source) // 0) < length($source)) {
    my $start = pos($source) // 0;
    $source =~ m{\G
      (?<comment> //[^\n]* | /\* .*? (?:\*/|\z) )
      |(?<string> '(?:\\.|[^'\\\n])*'? | "(?:\\.|[^"\\\n])*"? )
      |(?<template> \x60(?:\\.|[^\x60\\])*\x60? )
      |(?<regex> /(?:\\.| \[(?:\\.|[^\]\\\n])*\] | [^/\\\[\n] )+/[A-Za-z]* )
      |(?<word> [\p{L}\p{N}_\$]+ )
      |(?<space> \s+ )
      |(?<other> . )
    }gxsd or die "could not tokenize source at character $start\n";

    my ($kind, $token);
    for my $candidate (qw(comment string template regex word space other)) {
      if (defined $+{$candidate}) {
        ($kind, $token) = ($candidate, $+{$candidate});
        last;
      }
    }
    die "lexer matched no token at character $start\n" unless defined $kind;

    if ($kind eq 'regex' && !regex_may_start(\@previous)) {
      pos($source) = $start + 1;
      ($kind, $token) = ('other', substr($source, $start, 1));
    }
    next if $kind eq 'comment' || $kind eq 'space';

    if ($kind eq 'string' && @previous) {
      my $after_import = $previous[-1] eq 'import';
      my $after_import_paren = @previous >= 2 && $previous[-2] eq 'import' && $previous[-1] eq '(';
      if ($previous[-1] eq 'from' || $after_import || $after_import_paren) {
        my $specifier = substr($token, 1, length($token) - 2);
        if (index($specifier, './') == 0 || index($specifier, '../') == 0) {
          push @specs, $specifier;
        }
      }
    }
    push @previous, $token;
    shift @previous if @previous > 2;
  }

  return @specs;
}

sub normalized_join {
  my ($directory, $specifier) = @_;
  my $path = length($directory) ? "$directory/$specifier" : $specifier;
  my $absolute = $path =~ m{^/};
  my $double_slash = $path =~ m{^//(?!/)};
  my @parts;

  for my $part (split m{/+}, $path) {
    next if $part eq '' || $part eq '.';
    if ($part eq '..') {
      if (@parts && $parts[-1] ne '..') {
        pop @parts;
      } elsif (!$absolute) {
        push @parts, $part;
      }
      next;
    }
    push @parts, $part;
  }

  my $normalized = join '/', @parts;
  if ($absolute) {
    return ($double_slash ? '//' : '/') . $normalized if length $normalized;
    return $double_slash ? '//' : '/';
  }
  return length($normalized) ? $normalized : '.';
}

for my $name (@names) {
  open my $source_fh, '<:raw', "$directory/$name" or die "could not read $directory/$name: $!\n";
  local $/;
  my $source_bytes = <$source_fh>;
  close $source_fh or die "could not close $directory/$name: $!\n";
  my $source = decode('UTF-8', defined($source_bytes) ? $source_bytes : '', FB_DEFAULT);
  $source =~ s/\r\n?/\n/g;  # line ends read as the old text-mode scan read them: CRLF and a lone CR become LF
  my %seen;

  for my $specifier (relative_specs($source)) {
    next if $seen{$specifier}++;
    my $target = normalized_join($directory, $specifier);
    print "$name imports $specifier, which does not exist\n" unless -f $target;
  }
}
PERL
) || { printf 'driver-manifest-check: could not scan the imports of the .mjs files in %s\n' "$dir" >&2; exit 1; }
if [[ -n $imports ]]; then
  while IFS= read -r line; do fail "$line"; done <<<"$imports"
fi

if (( failures > 0 )); then
  exit 1
fi
printf '%s/%s\n' "$ok_entries" "$entries"
