#!/usr/bin/env bash
# The served-bytes mask of an improve round: a filter that reads a served document on standard input and writes it
# on standard output with only the values that name a side's build or run tree masked, so a served-byte comparison
# of the two sides compares content alone. It takes no arguments, reads no configuration and writes no file; every
# byte outside the two masks passes through unchanged, and a missing final newline stays missing.
#
#   dev/improve/served-bytes-mask.sh < served-document > masked-document
#
# Two masks, each a fixed token:
#   window.SESSIONS_ROOT = "..."   the quoted value becomes <SESSIONS-ROOT>, with the whitespace around `=` kept;
#   charliebot-release-trial-<decimal uid>-<12 lowercase hex>   a complete path segment becomes <TRIAL-TREE>,
#                                  inside longer paths and file: URLs alike. A segment with a prefix or a suffix,
#                                  a commit part that is not exactly 12 lowercase hexadecimal characters, or a uid
#                                  that is not decimal digits is not masked. No other byte changes: no timestamps,
#                                  session ids, event ids, UUIDs, ports, nonces, home paths or build labels.
exec perl -e '
binmode STDIN, ":raw";
binmode STDOUT, ":raw";
while (my $line = <STDIN>) {
  $line =~ s{
    (?<![A-Za-z0-9_.\$])window\.SESSIONS_ROOT([ \t]*=[ \t]*)"(?:[^"\\\n]|\\.)*"
  }{window.SESSIONS_ROOT${1}<SESSIONS-ROOT>}gx;
  $line =~ s/(?<![A-Za-z0-9._~-])charliebot-release-trial-[0-9]+-[0-9a-f]{12}(?![A-Za-z0-9._~-])/<TRIAL-TREE>/g;
  print $line;
}
'
