#!/usr/bin/env perl
# Build the rsync filter rules that protect locally ignored paths from the sync's delete.
#
# The sync's `--filter=:- .gitignore` reads the root .gitignore only. git's own ignore machinery
# also reads nested .gitignore files, .git/info/exclude, and the global excludes, so a path the
# root file does not name would still be deleted on the remote side. This program reads the
# remote tree's paths, NUL-separated, on standard input, asks git which of them the local tree
# ignores, and writes an H (hidden from the sender) and a P (protected from delete) rule for each
# path and each of its parent directories.
#
# The rules go to the rules file named by the second argument, one rule per line, so the rsync
# argument list does not grow with the number of ignored paths (ARG_MAX). A rule whose path holds
# a CR or LF cannot sit on one line of a rules file, so the program writes it to standard output
# instead, as a NUL-terminated `--filter` argument. The rules file is written even when it is
# empty, so a sync never reads rules from an earlier run.

use strict;
use warnings;

sub fail {
  my ($message) = @_;
  print STDERR "git-ignore-filters: $message\n";
  exit 2;
}

sub spool {
  my ($data) = @_;
  my $path = "/tmp/git-ignore-filters.$$.spool";
  open my $file, '>', $path or fail("cannot write the spool file: $!");
  binmode $file;
  print $file $data;
  close $file or fail("cannot write the spool file: $!");
  return $path;
}

# Run one git command with the NUL file on its standard input and the output in a spool file, so
# neither direction can deadlock on a pipe. git's stderr passes through.
sub capture_nul {
  my ($root, $args, $input_path) = @_;
  my $output_path = "/tmp/git-ignore-filters.$$.out";
  my $redirects = '< ' . quotemeta($input_path) . ' > ' . quotemeta($output_path);
  my @command = ('git', '-C', $root, @$args);
  my $status = system(join(' ', map { quotemeta } @command) . " $redirects");
  if ($? == -1) {
    fail("cannot run $command[0]: $!");
  }
  my $code = $status >> 8;
  # check-ignore exits 1 when some paths are ignored, which is not a failure here.
  if ($code != 0 && $code != 1) {
    unlink $output_path;
    exit $code;
  }
  open my $file, '<', $output_path or fail("cannot read the output spool: $!");
  binmode $file;
  my $output = do { local $/; <$file> };
  close $file;
  unlink $output_path;
  return $output;
}

sub escape {
  my ($path) = @_;
  $path =~ s/([\\*?\[\]])/\\$1/g;
  return $path;
}

# The rules for the paths that the local tree ignores, in the order the sync has always applied them.
sub ignore_rules {
  my ($root, $remote_paths) = @_;
  my $input_path = spool($remote_paths);

  my %paths;
  my $checked = capture_nul($root, ['check-ignore', '-z', '--stdin'], $input_path);
  my $listed = capture_nul($root,
    ['ls-files', '--others', '--ignored', '--exclude-standard', '--directory', '-z'], $input_path);
  unlink $input_path;
  $paths{$_} = 1 for grep { length } split /\0/, "$checked\0$listed";

  my %rules;
  for my $path (sort keys %paths) {
    $rules{"H\t$path"} = 1;
    $rules{"P\t$path"} = 1;
    my @parts = split m{/}, ($path =~ s{/+\z}{}r);
    $rules{"P\t" . join('/', @parts[0 .. $_]) . '/'} = 0 for 0 .. $#parts - 1;
  }
  my @lines;
  for my $rule (sort keys %rules) {
    my ($action, $path) = split /\t/, $rule, 2;
    push @lines, "$action /" . escape($path);
  }
  return @lines;
}

# Writes the rules that fit on one line to the rules file, and each other rule to standard output as a
# NUL-terminated `--filter` argument.
sub write_rules {
  my ($rules_path, @rules) = @_;
  open my $file, '>', $rules_path or fail("cannot write the rules file: $!");
  binmode $file;
  for my $rule (@rules) {
    if ($rule =~ /[\r\n]/) {
      print "--filter=$rule\0";
    } else {
      print $file "$rule\n";
    }
  }
  close $file or fail("cannot write the rules file: $!");
  return;
}

sub main {
  my ($root, $rules_path) = @ARGV;
  fail('usage: git-ignore-filters.pl <local tree root> <rules file>')
    unless defined $root && -d $root && defined $rules_path;
  binmode STDIN;
  binmode STDOUT;
  # Drain standard input before any early return: a feeder still writing would die of SIGPIPE
  # and the sync would read the death as a failure.
  my $remote_paths = do { local $/; my $input = <STDIN>; $input // '' };
  # A tree outside git has no ignore rules and nothing to protect.
  my @rules = ();
  if (system('git -C ' . quotemeta($root) . ' rev-parse --git-dir >/dev/null 2>&1') == 0) {
    @rules = ignore_rules($root, $remote_paths);
  }
  write_rules($rules_path, @rules);
  return;
}

main();
