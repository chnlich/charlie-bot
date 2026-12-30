#!/usr/bin/env bash
# The served-bytes mask of an improve round: a filter that reads a served document on standard input and writes it
# on standard output with only the values that differ between two serve trials of one commit masked, so a served-byte
# comparison of the two sides compares content alone. It takes no arguments, reads no configuration and writes no file;
# every byte outside the masks passes through unchanged, and a missing final newline stays missing.
#
#   dev/improve/served-bytes-mask.sh < served-document > masked-document
#
# Two masks name a side's build or run tree, each a fixed token:
#   window.SESSIONS_ROOT = "..."   the quoted value becomes <SESSIONS-ROOT>, with the whitespace around `=` kept;
#   charliebot-release-trial-<decimal uid>-<12 lowercase hex>   a complete path segment becomes <TRIAL-TREE>,
#                                  inside longer paths and file: URLs alike. A segment with a prefix or a suffix,
#                                  a commit part that is not exactly 12 lowercase hexadecimal characters, or a uid
#                                  that is not decimal digits is not masked.
#
# The third mask covers the chat page's config fingerprint:
#   globalThis.SHELL_CONFIG = "..."  a quoted value of exactly 16 lowercase hexadecimal characters becomes
#                                    <SHELL-CONFIG>, with the whitespace around `=` kept; any other value stays.
# It is a hash over config values that include the sessions root (rust/crates/runtime/session-api/src/shell_config.rs),
# whose path names the side's tree. The page also shows the model tables, the access-key switch and the sessions root
# themselves, so a change among them still differs outside the hash.
#
# The fourth mask covers the default manager session, which each trial server creates at its start under one fixed id
# (default_manager_session_id, rust/crates/features/cron/src/default_manager.rs). It reads two lines of the chat page:
#   const SESSION_BOOTSTRAP = {...};   when the `session` object's id is that id: its created_at, updated_at and
#                                      created_by_event.event_id become <MANAGER-CREATED-AT>, <MANAGER-UPDATED-AT>
#                                      and <MANAGER-EVENT-ID>;
#   const INITIAL_SESSIONS = {...};    when the first row of the column-encoded listing is that session: the event_id
#                                      of the first created_by_event cell becomes <MANAGER-EVENT-ID>, and the
#                                      delta-encoded updated_at column is written as <MANAGER-UPDATED-AT>, then the
#                                      second row's absolute epoch minute in place of its delta, then the other deltas
#                                      as served. The first cell of the created_at column, the minute at which the
#                                      trial's server started the session, becomes <MANAGER-CREATED-AT> when it is a
#                                      decimal number and `$encoded` does not name the column.
# The same fields of every other session stay. A document that holds the session in any other form passes unchanged
# by this mask, so the comparison fails and shows the case. No other byte changes: no other timestamp, session id,
# event id, UUID, port, nonce, home path or build label.
exec perl -e '
use MIME::Base64 qw(encode_base64url);

my $manager = "5c8c312d-fd22-5991-8bc8-ed8fa419a76a";
# The listing packs the row ids into one base64url string. Its first 21 characters hold all but the last 2 bits of
# the first id, and those 2 bits leave 16 possible values for the 22nd character.
(my $hex = $manager) =~ tr/-//d;
my $packed_head = substr(encode_base64url(pack("H*", $hex)), 0, 21);
my @alphabet = ("A" .. "Z", "a" .. "z", 0 .. 9, "-", "_");
my $tail = (hex(substr($hex, -1)) & 3) * 16;
my $packed_next = join "", map { quotemeta } @alphabet[$tail .. $tail + 15];
my $listed_first = qr/\A"\Q$packed_head\E[$packed_next]/;

my $string = qr/"(?:[^"\\]++|\\.)*+"/;
my $value = qr/(?<value>$string|[\[\{](?:[^\[\]\{\}"]++|$string|(?&value))*+[\]\}]|[^,\[\]\{\}" ]++)/;
my $uuid = qr/"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"/;
my $time = qr/"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?Z"/;
my $manager_event = qr/\{"event_id": \K$uuid(?=, "session_id": "\Q$manager\E"\})/;

# The members of the JSON object that starts at $at, as name => [offset, length] of each value; none for other text.
sub members {
  my ($text, $at) = @_;
  my %found;
  pos($$text) = $at;
  $$text =~ /\G\{/gc or return;
  while ($$text =~ /\G($string): ?$value(?:, ?|(?=\}))/gc) {
    $found{substr($1, 1, -1)} = [$-[2], $+[2] - $-[2]];
  }
  return $$text =~ /\G\}/gc ? %found : ();
}

sub text_of { my ($text, $span) = @_; return $span ? substr($$text, $span->[0], $span->[1]) : ""; }

# Replaces the later spans first, so each earlier offset still holds.
sub replace_spans {
  my ($text, @edits) = @_;
  substr($$text, $_->[0][0], $_->[0][1]) = $_->[1] for sort { $b->[0][0] <=> $a->[0][0] } @edits;
}

sub mask_bootstrap {
  my ($line, $at) = @_;
  my %page = members($line, $at);
  my %session = $page{session} ? members($line, $page{session}[0]) : ();
  return unless text_of($line, $session{id}) eq qq("$manager");
  my @edits;
  for (["created_at", "<MANAGER-CREATED-AT>"], ["updated_at", "<MANAGER-UPDATED-AT>"]) {
    my ($field, $token) = @$_;
    push @edits, [$session{$field}, $token] if text_of($line, $session{$field}) =~ /\A$time\z/;
  }
  my $event = text_of($line, $session{created_by_event});
  push @edits, [$session{created_by_event}, $event] if $event =~ s/\A$manager_event/<MANAGER-EVENT-ID>/;
  replace_spans($line, @edits);
}

sub mask_listing {
  my ($line, $at) = @_;
  my %columns = members($line, $at);
  my $encoded = text_of($line, $columns{q($encoded)});
  return unless $encoded =~ /"id": "uuid-b64"/ && text_of($line, $columns{id}) =~ $listed_first;
  my @edits;
  my $events = text_of($line, $columns{created_by_event});
  push @edits, [$columns{created_by_event}, $events] if $events =~ s/\A\[$manager_event/<MANAGER-EVENT-ID>/;
  my $created = text_of($line, $columns{created_at});
  if ($encoded !~ /"created_at":/ && $created =~ s/\A\[\K[0-9]+(?=[,\]])/<MANAGER-CREATED-AT>/) {
    push @edits, [$columns{created_at}, $created];
  }
  my $times = text_of($line, $columns{updated_at});
  if ($encoded =~ /"updated_at": "delta"/
      && $times =~ s{\A\[\K([0-9]+)(?:,(-?[0-9]+))?(?=[,\]])}
                    {"<MANAGER-UPDATED-AT>" . (defined $2 ? "," . ($1 + $2) : "")}e) {
    push @edits, [$columns{updated_at}, $times];
  }
  replace_spans($line, @edits);
}

binmode STDIN, ":raw";
binmode STDOUT, ":raw";
while (my $line = <STDIN>) {
  $line =~ s{
    (?<![A-Za-z0-9_.\$])window\.SESSIONS_ROOT([ \t]*=[ \t]*)"(?:[^"\\\n]|\\.)*"
  }{window.SESSIONS_ROOT${1}<SESSIONS-ROOT>}gx;
  $line =~ s{
    (?<![A-Za-z0-9_.\$])globalThis\.SHELL_CONFIG([ \t]*=[ \t]*)"[0-9a-f]{16}"
  }{globalThis.SHELL_CONFIG${1}<SHELL-CONFIG>}gx;
  $line =~ s/(?<![A-Za-z0-9._~-])charliebot-release-trial-[0-9]+-[0-9a-f]{12}(?![A-Za-z0-9._~-])/<TRIAL-TREE>/g;
  if ($line =~ /\A[ \t]*const SESSION_BOOTSTRAP = /) {
    mask_bootstrap(\$line, $+[0]);
  } elsif ($line =~ /\A[ \t]*const INITIAL_SESSIONS = /) {
    mask_listing(\$line, $+[0]);
  }
  print $line;
}
'
