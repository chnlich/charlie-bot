# The build host side of the hourly sweep. remote-exec.pl loads this file after its own helpers are defined, so the
# functions here call its tree, owner and listing helpers.
#
# --sweep-state prints what the run side plans from: each tree directory (D), each owner record with its modification
# time (O), and each last-use record (L). --sweep-list prints the listing of each tree it reads on stdin, and
# --sweep-batch decides and removes each tree it reads on stdin, by sweep_build_tree's checks. A call reads its whole
# input before it acts, so a lost connection before the call starts changes nothing.
#
# List and batch take a time budget in seconds, counted from their own start, and check it before each tree. The first
# tree of a call is always handled, so a slow call still makes progress. Each tree runs in a child process: a failure in
# one tree ends only that tree, reported as error:<status>, and the next tree still runs.
#
# A lost connection shows as a failed write to the caller. The batch ignores SIGPIPE, HUP, INT and TERM, so a tree whose
# removal has started finishes it, and the call stops at the next tree when its output no longer reaches the caller.

use strict;
use warnings;
use Time::HiRes ();

# The runner's state directory, set by remote-exec.pl before this file loads. A file loaded with `do` cannot see
# remote-exec.pl's lexicals, so the variable is a package variable there.
our $base;

# The exit status of a tree's child when the tree owner lock stayed held to the batch's deadline. The child exits with
# it before any change, so the parent reports the tree as not reached.
my $LOCK_HELD_EXIT = 75;

# Writes to the caller. A failed write ends the call with its status, after the tree in progress has finished.
sub out {
  print @_ or fail(2, "cannot write the sweep result: $!");
}

# Runs $work in a child process and returns the child's wait status, which is 0 when the work finished.
sub run_tree_in_child {
  my ($work) = @_;
  my $pid = fork();
  fail(2, "cannot fork for a build host tree: $!") unless defined $pid;
  if ($pid == 0) {
    $work->();
    exit 0;
  }
  waitpid($pid, 0) == $pid or fail(2, "cannot wait for a build host tree: $!");
  return $?;
}

# The exit code of a child's wait status, or 128 plus the signal that ended it.
sub child_exit_code {
  my ($status) = @_;
  return 128 + ($status & 127) if $status & 127;
  return $status >> 8;
}

sub read_input_lines {
  my @lines = <STDIN>;
  chomp @lines;
  return @lines;
}

sub entry_names {
  my ($dir) = @_;
  opendir my $handle, $dir or fail(2, "cannot read $dir: $!");
  my @names = sort grep { $_ ne '.' && $_ ne '..' } readdir $handle;
  closedir $handle or fail(2, "cannot close $dir: $!");
  return @names;
}

# The base64 of a regular file's bytes, '-' for a symbolic link or another kind of entry, or undef when the file is gone.
# A record that a removal or claim takes after the listing has no state to report, so its gone read is not a failure.
# A link is read as '-' itself, so the run side fails on it, as it does on a dangling link.
sub record_field {
  my ($path) = @_;
  return '-' if -l $path;
  open my $file, '<', $path or do {
    return undef if $!{ENOENT};
    fail(2, "cannot read $path: $!");
  };
  unless (-f $file) {
    close $file or fail(2, "cannot close $path: $!");
    return '-';
  }
  local $/;
  my $text = <$file>;
  close $file or fail(2, "cannot close $path: $!");
  return encode_base64($text, '');
}

# Prints the state of the build host that the run side plans from: "D <name>" for each tree directory, "O <name> <mtime>
# <base64 record or ->" for each owner record, and "L <name> <epoch or ->" for each last-use record. A last-use record
# that is not a regular file of one epoch line prints "-", and its tree then goes to the batch, which reports it.
sub sweep_state {
  $| = 1;
  for my $name (entry_names("$base/trees")) {
    my $path = "$base/trees/$name";
    out("D $name\n") if -d $path && !-l $path;
  }
  for my $name (entry_names("$base/tree-owners")) {
    my $path = "$base/tree-owners/$name";
    # A record that a removal or claim took after the listing has no state to report.
    my @stat = Time::HiRes::lstat($path);
    next unless @stat;
    my $encoded = record_field($path) // next;
    out("O $name $stat[9] $encoded\n");
  }
  return unless -d "$base/tree-last-use";
  for my $name (entry_names("$base/tree-last-use")) {
    my $path = "$base/tree-last-use/$name";
    my $epoch = '-';
    # A last-use record that a removal took reads as no record, which is what '-' means here.
    my $field = record_field($path) // '-';
    if ($field ne '-') {
      my $text = decode_base64($field);
      $epoch = $1 if $text =~ /\A([0-9]+)\n\z/;
    }
    out("L $name $epoch\n");
  }
}

# Prints the listing of each tree on stdin's lines "<live|gone>\t<name>", in that order: "T <base64 name>", then the
# entry lines of the tree, ending with its "C - " line. A tree whose listing cannot be read prints "E - <base64 message>"
# instead. The listing reads a tree's entries, so each listed tree's owner record is touched, as the batch does: a tree
# the budget reached goes behind the trees it did not reach. A dry run touches nothing.
sub sweep_list {
  my ($caller_host, $budget_seconds, $dry_run) = @_;
  fail(2, "the listing budget must be a whole number of seconds: $budget_seconds")
    unless $budget_seconds =~ /\A[0-9]+\z/;
  fail(2, "dry-run must be 0 or 1: $dry_run") unless $dry_run =~ /\A[01]\z/;
  local $SIG{PIPE} = 'IGNORE';
  my $deadline = time() + $budget_seconds;
  $| = 1;
  my $listed = 0;
  for my $request (read_input_lines()) {
    my ($kind, $name) = split /\t/, $request, 2;
    fail(2, "a tree listing kind must be live or gone: $kind") unless defined $name && $kind =~ /\A(?:live|gone)\z/;
    fail(2, "a listing names an unsafe build host tree: $name") unless $name =~ /\A[A-Za-z0-9._-]+\z/;
    last if $listed && time() >= $deadline;
    tree_request($caller_host, "$base/trees/$name");
    out('T ', encode_base64($name, ''), "\n");
    $listed++;
    my $status = run_tree_in_child(sub {
      my $tree = "$base/trees/$name";
      if (!-d $tree || -l $tree) {
        out('E - ', encode_base64('cannot enter the tree', ''), "\n");
        return;
      }
      if (!-e "$tree/.git" && !-l "$tree/.git") {
        out('E - ', encode_base64('the tree has no git repository', ''), "\n");
        return;
      }
      out("$_\n") for tree_entry_listing($tree, $kind eq 'live');
    });
    out('E - ', encode_base64('the tree listing failed', ''), "\n") if $status != 0;
    touch_owner_record($name) unless $dry_run;
  }
}

# Sets the owner record's modification time to now. The local sweep reads the trees oldest owner record first, so a tree
# this call reached goes behind the trees it did not reach, and a cut call resumes with them. The record's content is
# unchanged, and nothing else reads its modification time.
sub touch_owner_record {
  my ($name) = @_;
  my $path = "$base/tree-owners/$name";
  return unless -f $path && !-l $path;
  # A record that a concurrent removal took between the check and the touch has nothing left to touch.
  return if utime(undef, undef, $path);
  return if $!{ENOENT};
  fail(2, "cannot touch tree owner record $path: $!");
}

# Decides and removes each tree on stdin's lines "<name>\t<root state>\t<listing digest or ->", in the order given.
# Prints "<name>\t<outcome>" for each tree decided, "<name>\terror:<status>" for a tree whose decision failed, then
# "done", or "cut" when the budget ended the call first. The wait for the tree owner lock ends at the same deadline: a
# tree whose wait reaches it is not changed, the call prints "<name>\tlock-held" and stops, and no "done" follows.
# A tree's owner record is touched only after its decision, so an unreached tree keeps its place in the next sweep.
sub sweep_batch {
  my ($caller_host, $budget_seconds, $retention_days, $dry_run) = @_;
  fail(2, "the batch budget must be a whole number of seconds: $budget_seconds")
    unless $budget_seconds =~ /\A[0-9]+\z/;
  fail(2, "dry-run must be 0 or 1: $dry_run") unless $dry_run =~ /\A[01]\z/;
  # A signal that reached a removal would stop it part way, so the batch and its children ignore them. The budget and a
  # failed write to the caller end the call at a tree boundary instead.
  local @SIG{qw(PIPE HUP INT TERM)} = ('IGNORE') x 4;
  my $deadline = time() + $budget_seconds;
  $| = 1;
  my $decided = 0;
  for my $line (read_input_lines()) {
    my ($name, $root_state, $digest) = split /\t/, $line, -1;
    fail(2, "a sweep decision names an unsafe build host tree: $line")
      unless defined $digest && $name =~ /\A[A-Za-z0-9._-]+\z/;
    if ($decided && time() >= $deadline) {
      out("cut\n");
      return;
    }
    my $status = run_tree_in_child(sub {
      my $outcome = sweep_build_tree($caller_host, "$base/trees/$name", $root_state, $retention_days, $dry_run,
        $digest, $deadline);
      exit $LOCK_HELD_EXIT if $outcome eq 'lock-held';
      out("$name\t$outcome\n");
    });
    if (child_exit_code($status) == $LOCK_HELD_EXIT) {
      out("$name\tlock-held\n");
      return;
    }
    touch_owner_record($name) unless $dry_run;
    out("$name\terror:" . child_exit_code($status) . "\n") if $status != 0;
    $decided++;
  }
  out("done\n");
}

1;
