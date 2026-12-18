#!/usr/bin/env perl
# The run side of the build host sweep, decided in one process so that the cost does not grow with a fork per tree.
# sweep.sh reads the decisions and makes the build host calls; the rules that select a tree are the ones in sweep.sh's
# header and in remote-exec.pl's sweep_build_tree, and this file applies them as they stand.
#
# plan  reads the build host state (--state: tree names, owner records with their modification times, last-use records)
#       and the closed task roots (--closed), and prints one line per tree that the sweep asks about, ordered by the
#       owner record's modification time (oldest first; a tree with no owner record counts as mtime 0), then by name:
#       name, mtime, action (sweep or foreign), root state (live or gone), reason (closed or -), listing (1 when the
#       tree takes the immediate-removal rule and its listing is read), young (1 when a live tree's last use is inside the
#       retention age), root (base64 of the recorded local root, or -), host (the recorded caller host, or -), and
#       record (1 when an owner record exists). The order is the order in which a cut sweep resumes.
# keep  reads the plan's lines and the listing of the immediate-removal trees, and prints for each: name, status (keep,
#       ready or undecided), listing digest, and the reason in base64 (or -). A tree with no listing is undecided.
#
# A field that is empty is written as -, because a tab-separated read cannot tell an empty field from a missing one.

use strict;
use warnings;
use Digest::SHA qw(sha256_hex);
use MIME::Base64 qw(decode_base64 encode_base64);

my $NAME_PATTERN = qr/\A[A-Za-z0-9._-]+\z/;

sub fail_sweep {
  my ($message) = @_;
  print STDERR "sweep: $message\n";
  exit 2;
}

sub read_lines {
  my ($path) = @_;
  open my $file, '<', $path or fail_sweep("cannot read $path: $!");
  my @lines = <$file>;
  close $file or fail_sweep("cannot close $path: $!");
  chomp @lines;
  return @lines;
}

# The owner record's caller host, local root and format, from its decoded text. A current record is host=<host> on the
# first line and root=<absolute path> on the second; a legacy record is one absolute path. Returns nothing when invalid.
sub parse_owner_record {
  my ($record) = @_;
  $record =~ s/\n\z//;
  if ($record !~ /\n/) {
    return unless $record =~ m{\A/};
    return ('legacy', undef, $record);
  }
  my ($host_line, $root_line) = split /\n/, $record, 2;
  return unless defined $root_line && $host_line =~ /\Ahost=/ && $root_line =~ /\Aroot=/ && $root_line !~ /\n/;
  my $host = substr($host_line, 5);
  my $root = substr($root_line, 5);
  return unless $host =~ /\A[A-Za-z0-9._-]+\z/ && $root =~ m{\A/};
  return ('current', $host, $root);
}

sub field {
  my ($value) = @_;
  return defined $value && length $value ? $value : '-';
}

sub plan {
  my (%arg) = @_;
  my %closed = map { $_ => 1 } grep { length } read_lines($arg{closed});
  my (%listed, %owner, %last_use);
  for my $line (read_lines($arg{state})) {
    my ($kind, $name, $value, $encoded) = split / /, $line, 4;
    if ($kind eq 'D') {
      $listed{$name} = 1;
    } elsif ($kind eq 'O') {
      $owner{$name} = [$value, $encoded];
    } elsif ($kind eq 'L') {
      $last_use{$name} = $value unless $value eq '-';
    } else {
      fail_sweep("the build host state has an unknown line kind: $kind");
    }
  }
  my %mtime_of = map { $_ => $owner{$_}[0] } keys %owner;
  my %all = map { $_ => 1 } (keys %listed, keys %owner);
  # A tree with no owner record sorts first, as its mtime is 0. Every sweep it costs a last-use read, and a tree that is
  # not young also costs a git status and a process scan in the batch, until the sweep removes it or a claim gives it a
  # record. The batch keeps this order.
  my @names = sort { ($mtime_of{$a} // 0) <=> ($mtime_of{$b} // 0) || $a cmp $b } keys %all;
  for my $name (@names) {
    fail_sweep("build host name is unsafe: $name") unless $name =~ $NAME_PATTERN;
    my $entry = $owner{$name};
    if (!$entry) {
      next unless $listed{$name};
      emit_plan($name, '0', 'sweep', 'live', '', 0, young(\%last_use, $name, 'live', $arg{now}, $arg{retention}),
        undef, undef, 0);
      next;
    }
    my ($mtime, $encoded) = @$entry;
    fail_sweep("cannot read the local-root record for build host tree $name (status 2): "
      . 'tree owner record is not a regular file') if $encoded eq '-';
    my ($format, $host, $root) = parse_owner_record(decode_base64($encoded));
    fail_sweep("build host tree $name has an invalid owner record") unless defined $format;
    if ($format eq 'current' && $host ne $arg{caller}) {
      emit_plan($name, $mtime, 'foreign', 'live', '', 0, 0, $root, $host, 1);
      next;
    }
    my $state = -d $root ? 'live' : 'gone';
    my $reason = ($format eq 'current' && $state eq 'live' && $closed{$root}) ? 'closed' : '';
    my $listing = ($format eq 'current' && $listed{$name} && ($state eq 'gone' || $reason ne '')) ? 1 : 0;
    my $sweep_state = $reason ne '' ? 'closed' : $state;
    my $young = young(\%last_use, $name, $sweep_state, $arg{now}, $arg{retention});
    emit_plan($name, $mtime, 'sweep', $state, $reason, $listing, $young, $root, $host, 1);
  }
}

sub young {
  my ($last_use, $name, $state, $now, $retention_days) = @_;
  return 0 unless $state eq 'live' && defined $last_use->{$name};
  return $now - $last_use->{$name} < $retention_days * 86400 ? 1 : 0;
}

sub emit_plan {
  my ($name, $mtime, $action, $state, $reason, $listing, $young, $root, $host, $record) = @_;
  my $root_field = defined $root ? encode_base64($root, '') : undef;
  print join("\t", $name, field($mtime), $action, $state, field($reason), $listing, $young, field($root_field),
    field($host), $record), "\n";
}

# Quotes a file name for a log line, as bash's printf %q does for the characters a file name can hold.
sub shell_quote {
  my ($text) = @_;
  return $text if $text =~ m{\A[A-Za-z0-9_\@%+=:,./-]+\z};
  (my $quoted = $text) =~ s/([^A-Za-z0-9_\@%+=:,.\/-])/\\$1/g;
  $quoted =~ s/\\\n/\\n/g;
  return $quoted;
}

sub keep_reason {
  my ($prefix, $message, $unique) = @_;
  return "$prefix and its entries cannot be checked: $message" if length $message;
  return '' unless @$unique;
  my @shown = map { shell_quote($_) } @$unique[0 .. ($#$unique < 4 ? $#$unique : 4)];
  my $names = join ', ', @shown;
  $names .= ', ...' if @$unique > 5;
  return "$prefix and it holds " . scalar(@$unique)
    . " untracked or uncommitted files that exist nowhere else: $names";
}

# Reads the listing blocks: a "T <base64 name>" line starts a tree's block, which runs to the next T line.
sub read_listing_blocks {
  my ($path) = @_;
  my %block;
  my $name;
  for my $line (read_lines($path)) {
    if ($line =~ /\AT (\S*)\z/) {
      $name = decode_base64($1);
      $block{$name} = [];
      next;
    }
    push @{ $block{$name} }, $line if defined $name;
  }
  return %block;
}

sub keep {
  my (%arg) = @_;
  my %block = read_listing_blocks($arg{listing});
  for my $line (read_lines($arg{plan})) {
    my ($name, undef, $action, $state, $reason, $listing, undef, $root_field) = split /\t/, $line, -1;
    next unless $action eq 'sweep' && $listing eq '1';
    my $lines = $block{$name};
    if (!defined $lines) {
      print join("\t", $name, 'undecided', '-', '-'), "\n";
      next;
    }
    my $digest = sha256_hex(join "\n", @$lines);
    my $root = $root_field eq '-' ? '' : decode_base64($root_field);
    my $prefix = $state eq 'gone' ? 'its recorded local directory is gone' : 'its task is closed';
    my $message = '';
    my @unique;
    my $complete = 0;
    for my $entry (@$lines) {
      my ($kind, $hash, $encoded) = split / /, $entry, 3;
      my $path = defined $encoded ? decode_base64($encoded) : '';
      if ($kind eq 'C') {
        $complete = 1;
      } elsif ($kind eq 'E') {
        $message = $path;
      } elsif ($kind eq 'U') {
        push @unique, $path;
      } elsif ($kind eq 'H') {
        push @unique, $path unless local_copy_matches("$root/$path", $hash);
      } else {
        fail_sweep("the build host tree listing has an unknown line kind: $kind");
      }
    }
    $message = 'the listing ended before its last line' if $message eq '' && !$complete;
    my $text = keep_reason($prefix, $message, \@unique);
    my $status = length $text ? 'keep' : 'ready';
    print join("\t", $name, $status, $digest, length $text ? encode_base64($text, '') : '-'), "\n";
  }
}

# Whether the local root holds a regular file at $path, which is not a symbolic link, with the content hash $hash.
sub local_copy_matches {
  my ($path, $hash) = @_;
  return 0 unless -f $path && !-l $path;
  open my $file, '<', $path or return 0;
  binmode $file;
  my $sha = Digest::SHA->new(256);
  $sha->addfile($file);
  close $file;
  return $sha->hexdigest eq $hash ? 1 : 0;
}

sub parse_args {
  my ($mode, @args) = @_;
  my %arg;
  while (@args) {
    my ($key, $value) = splice(@args, 0, 2);
    fail_sweep("unknown argument $key") unless $key =~ /\A--([a-z-]+)\z/;
    $arg{$1} = $value;
  }
  return %arg;
}

my ($mode, @rest) = @ARGV;
my %arg = parse_args($mode // '', @rest);
if (($mode // '') eq 'plan') {
  $arg{now} =~ /\A[0-9]+\z/ or fail_sweep("the current time must be a whole number of seconds");
  $arg{retention} =~ /\A[1-9][0-9]*\z/ or fail_sweep("tree retention age must be a positive whole number of days");
  plan(%arg);
} elsif (($mode // '') eq 'keep') {
  keep(%arg);
} else {
  fail_sweep("usage: sweep-plan.pl plan|keep ...");
}
