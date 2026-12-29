#!/usr/bin/env perl
# Build the rsync filter rules of the sync: which paths stay out, and which remote paths its delete keeps.
#
# In a git work tree git alone decides. rsync cannot read .gitignore as git does (it drops the `!`
# exceptions and hides tracked files that a pattern matches), so this program lists the paths that
# git ignores and does not track: the local ones, and those of the remote tree's paths, read
# NUL-separated on standard input with a `/` after each directory. It writes an H (hidden from the
# sender) and a P (protected from delete) rule for each, and a P rule for each parent directory. A
# submodule or nested repository is asked about its own paths. A listed path with a leading `/` is one that
# the remote tree's own .gitignore files ignore; it counts when the local tree lacks it, so a directory
# that ignores itself on the build host (a tool's cache) stays there. A tracked file under a directory that
# run.sh always excludes gets `+` rules, so the rules file must precede those excludes. A directory
# outside git gets one rule that makes rsync read its .gitignore files.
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

my $tmp_dir = $ENV{TMPDIR} || '/tmp';

sub spool {
  my ($data) = @_;
  my $path = "$tmp_dir/git-ignore-filters.$$.spool";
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
  my $output_path = "$tmp_dir/git-ignore-filters.$$.out";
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

# The NUL-separated output of one git listing.
sub list_nul {
  my ($root, @args) = @_;
  my $input_path = spool('');
  my $output = capture_nul($root, \@args, $input_path);
  unlink $input_path;
  return grep { length } split /\0/, $output;
}

# Adds to %$ignored the paths that git ignores and does not track, among the local paths and @$remote, and to
# %$included the `+` rules for tracked files under an always-excluded directory. Paths are relative to the sync root:
# $prefix names the repository at $root.
sub collect_paths {
  my ($root, $prefix, $remote, $ignored, $included) = @_;
  my @tracked = list_nul($root, 'ls-files', '--stage', '-z');
  my %nested;
  for my $entry (@tracked) {
    my ($mode, $path) = $entry =~ /\A(\d+) [^\t]*\t(.*)\z/s;
    if ($mode eq '160000') {
      $nested{"$path/"} = 1;
    } elsif ("/$prefix$path" =~ m{\A(.*?/__pycache__/|/\.venv/|/rust/target/)}) {
      my $excluded = $1;
      $included->{"- " . escape($excluded) . "**"} = 1;
      my @parts = split m{/}, "$prefix$path";
      $included->{"+ /" . escape(join('/', @parts[0 .. $_])) . '/'} = 1 for 0 .. $#parts - 1;
      $included->{"+ /" . escape("$prefix$path")} = 1;
    }
  }
  # An untracked nested repository is the one kind of entry this listing ends with a slash.
  $nested{$_} = 1 for grep { m{/\z} } list_nul($root, 'ls-files', '--others', '--exclude-standard', '-z');

  # check-ignore fails on a path inside a submodule, so each nested repository takes its own paths out.
  # find lists parents first. If a local symlink replaced a remote directory, check the link itself.
  # Git rejects both the trailing slash and any remaining remote children as beyond the link.
  my (@own, %links);
  for my $path (@$remote) {
    next if %links && grep { index($path, $_) == 0 } keys %links;
    if ($path =~ m{\A(.+)/\z}s && -l "$root/$1") {
      $links{$path} = 1;
      push @own, $1;
    } else {
      push @own, $path;
    }
  }
  for my $directory (sort keys %nested) {
    my @inside = grep { index($_, $directory) == 0 && $_ ne $directory } @own;
    @own = grep { index($_, $directory) != 0 || $_ eq $directory } @own;
    next unless -e "$root/$directory.git";
    my @relative = map { substr($_, length $directory) } @inside;
    collect_paths("$root/$directory", "$prefix$directory", \@relative, $ignored, $included);
  }

  my $input_path = spool(join('', map { "$_\0" } @own));
  my $checked = capture_nul($root, ['check-ignore', '-z', '--stdin'], $input_path);
  unlink $input_path;
  $ignored->{"$prefix$_"} = 1 for grep { length } split /\0/, $checked;
  $ignored->{"$prefix$_"} = 1
    for list_nul($root, 'ls-files', '--others', '--ignored', '--exclude-standard', '--directory', '-z');
  return;
}

# The rules of a git work tree. The `+` and `-` rules come first: rsync takes the first rule that matches.
sub ignore_rules {
  my ($root, $remote_paths) = @_;
  my (%paths, %included);
  my @remote = grep { length } split /\0/, $remote_paths;
  collect_paths($root, '', [grep { !m{\A/} } @remote], \%paths, \%included);
  # The local git cannot know a .gitignore that exists only on the build host.
  for my $path (map { m{\A/(.*)}s ? $1 : () } @remote) {
    $paths{$path} = 1 unless -e "$root/$path" || -l "$root/$path";
  }

  my %rules;
  for my $path (keys %paths) {
    $rules{"H\t$path"} = 1;
    $rules{"P\t$path"} = 1;
    my @parts = split m{/}, ($path =~ s{/+\z}{}r);
    $rules{"P\t" . join('/', @parts[0 .. $_]) . '/'} = 0 for 0 .. $#parts - 1;
  }
  # `+` sorts before `-`.
  my @lines = sort keys %included;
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
  my @rules = (':- .gitignore');
  if (system('git -C ' . quotemeta($root) . ' rev-parse --git-dir >/dev/null 2>&1') == 0) {
    @rules = ignore_rules($root, $remote_paths);
  }
  write_rules($rules_path, @rules);
  return;
}

main();
