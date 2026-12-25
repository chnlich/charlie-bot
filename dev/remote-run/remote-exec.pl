#!/usr/bin/env perl
# Run one synced-tree command or stop/remove a build-host tree.
#
# The runner sends this program one base64 payload: the synced tree root, the directory to run in,
# the CPython version the local project pins, and the command. On the build host it prepares the
# command's world and then runs it. Preparation, in order:
#
# - a short TMPDIR on the /dev/shm tmpfs, so release trial socket paths fit the trial's sun_path
#   preflight and a test's fsync does not wait on the build host's disk;
# - node_modules, when the tree has a package lockfile and no node_modules;
# - a rust-toolchain.toml's channel with its components and targets, and its targets otherwise;
# - the environment: the runner's cargo, uv, and node, then ~/.local/go/bin and ~/.pixi/bin, marked
#   REMOTE_RUN_EXEC=1 as this runner's execution endpoint;
# - a build slot with sccache for cargo other than cargo fmt (which builds nothing), cargo-capable uv commands, and
#   commands that name --cargo-build (a node round that compiles, such as pre-land-legs.mjs). The run's sccache server
#   listens on a socket in the run's TMPDIR and ends with the run; every run shares the one cache directory.
#
# A command run makes this process a child subreaper, so tmux servers and other daemons are adopted
# instead of reparented away. It stops descendants when the command exits, receives a signal, or
# loses its SSH output channel. Before a sync replaces a tree, its check keeps the tree when the activity lock or a
# process (cwd, exe, open fd or command line) holds it. The sweep and the make-room mode use the same checks and never
# stop a process. A shell cannot make itself a child subreaper, which is why this program is perl.
#
# Every command the run starts, the preparation steps included, runs inside a Landlock signal scope (ABI 6): it can
# signal only processes inside its own domain, which everything it starts inherits, so a command cannot end this
# account's service manager, another run or an improve round on this host. Writes stay unrestricted. This program
# itself stays outside the scope, so its descendant stop and its /proc reads of other processes still reach them. On a
# kernel below ABI 6 the run takes the PID-namespace form in remote-exec.namespace.pl; when `sudo -n` cannot create the
# namespace, the command runs unprotected and the runner prints one line that says the scope is off and why.
#
# Each of those commands also runs at oom_score_adj 500, which everything it starts inherits, the sccache server
# included: a host that runs out of memory ends them before this account's service manager. This program keeps its own
# value. A command whose value cannot be raised does not start.
#
# A command run has one memory limit of 20 GiB, without swap. Every process the runner starts for the command counts
# toward it, the preparation steps and the sccache server included, and so do the files they write to TMPDIR. This
# program itself does not, and neither does a process that the command starts through the user service manager. In the
# PID-namespace form every process of the namespace counts, and the program outside the namespace does not. When
# the kernel ends a process of the run because of the limit, the run exits nonzero and one stderr line says so. A run
# whose limit cannot be set does not start. The limit and its code are remote-exec.limit.pl, which this program loads
# and which is synced beside it.
#
# A tree's owner record and the tree change together under the tree owner lock: a claim writes the record and
# then creates the tree, and a sweep drops a record whose tree is missing or removes the tree and then its records.
# The sweep therefore never sees a claim half done. A tree's last-use record is written as the runner claims, syncs or
# runs in the tree, and the sweep reads it without walking the tree. The owner lock is always taken before a tree's
# activity lock, and a claim takes the activity lock without waiting. The hourly sweep's waits on the owner lock end at
# its call's budget; a command's waits do not.
#
# The --make-room mode removes the build directories of the caller's finished and least recently used trees (see
# @ROOM_TARGETS in remote-exec.room.pl); its code is that file, which this program loads and which is synced beside it.

use strict;
use warnings;

use Fcntl qw(:flock O_RDWR O_WRONLY O_CREAT O_TRUNC O_APPEND);
use Cwd qw(abs_path);
use Digest::SHA qw(sha256_hex);
use Errno qw(EACCES EINTR ENOENT ESRCH EWOULDBLOCK EAGAIN);
use File::Path qw(rmtree remove_tree);
use File::Find qw(find);
use IO::Poll qw(POLLERR POLLHUP POLLNVAL POLLOUT);
use MIME::Base64 qw(decode_base64 encode_base64);
use POSIX qw(uname strftime WNOHANG);
use Time::HiRes qw(time clock_gettime CLOCK_MONOTONIC);

my $STOP_WAIT_SECONDS = 8.0;
my $TERM_PHASE_SECONDS = 2.0;
my $SLOT_POLL_SECONDS = 0.5;
my $OWNER_LOCK_POLL_SECONDS = 0.2;
my $SLOT_WARN_AFTER_SECONDS = 5.0;
our $SLOT_COUNT = 4;
# The exit status of a run that reached its memory limit: that of a SIGKILL.
my $MEMORY_LIMIT_STATUS = 137;
# The oom_score_adj of every process a command run starts: above this account's service manager (100), so a host that
# runs out of memory ends the run's processes first.
my $COMMAND_OOM_SCORE_ADJ = 500;
my $SCCACHE_CACHE_SIZE = '50G';
my $CARGO_BUILD_JOBS = '4';
# TMPDIR lives on a tmpfs, where fsync returns at once. On a disk each fsync waits for the drive's flush, and a
# test that commits a SQLite database dozens of times then runs past the 0.15 s unit-test limit.
# The name is <prefix><pid>-<start ticks> in hex: at most 16 bytes for pid_max 327680 and a start below 2^36
# ticks, so TMPDIR is at most 25 bytes. The release trial's default temp root puts Chrome's socket at TMPDIR + 60 bytes
# and, for a 6-digit uid, tmux's socket at TMPDIR + 43 bytes. A serve test's --tree-root gives Chrome's socket at TMPDIR
# + 77 bytes. The preflight tests exercise the paths against trial.sh's socket-path limit. The sccache server's socket
# is at TMPDIR + 8 bytes.
my $TEMP_ROOT = '/dev/shm/';
my $TEMP_PREFIX = 'r';

my $PR_SET_PDEATHSIG = 1;
my $PR_SET_CHILD_SUBREAPER = 36;
my $SIGTERM_NUMBER = 15;
my %PRCTL_SYSCALL = ('x86_64' => 157, 'aarch64' => 167);

# The Landlock signal scope, the same boundary the improve sandbox applies to a round, here as three system calls in
# this program so a build host needs no compiled helper. The kernel assigns the landlock syscall numbers on every
# Linux architecture. ABI 6 adds the scoped ruleset; the ruleset handles no filesystem right, so writes stay open and
# only signals are confined to the command's own domain.
my $LANDLOCK_CREATE_RULESET = 444;
my $LANDLOCK_RESTRICT_SELF = 446;
my $LANDLOCK_CREATE_RULESET_VERSION = 1;
my $LANDLOCK_SCOPE_SIGNAL = 2;
my $LANDLOCK_SIGNAL_ABI = 6;
my $PR_SET_NO_NEW_PRIVS = 38;

our $shutdown_signal;   # The number of the first signal received, once received.
my $signal_scope_on;    # The run's signal-scope decision: undef until signal_scope_on() decides, then 0 or 1.
my $descendant_stop_failed = 0;
my $memory_limit_hit = 0;    # Set once memory_limit_reached() has reported the limit.
our $base;              # The runner's state directory on this host, under $HOME. remote-exec.sweep.pl reads it.
our $outer_lock;        # In a namespaced run, the state file whose lock the outer runner holds while it wants the run.

sub fail {
  my ($code, $message) = @_;
  print STDERR "remote-exec: $message\n";
  exit $code;
}

sub prctl_or_die {
  my ($option, $value) = @_;
  my ($machine) = (uname())[4];
  my $number = $PRCTL_SYSCALL{$machine};
  fail(2, "no prctl syscall number for $machine") unless defined $number;
  syscall($number, $option, $value, 0, 0, 0) == 0 or fail(2, "prctl($option) failed: $!");
}

sub monotonic {
  return clock_gettime(CLOCK_MONOTONIC());
}

# The current time in whole epoch seconds, the unit of a tree's last-use record.
sub now_seconds {
  return int(time());
}

sub which {
  my ($path, $name) = @_;
  for my $directory (split /:/, $path) {
    return "$directory/$name" if -x "$directory/$name";
  }
  return;
}

# The base is $HOME-relative by rule: no absolute path, no leading ~, no climb out of $HOME.
sub resolve_base {
  my $value = $ENV{REMOTE_RUN_REMOTE_BASE};
  $value = 'scripts/remote-run' unless defined $value && $value ne '';
  fail(2, "REMOTE_RUN_REMOTE_BASE must be a \$HOME-relative path: $value")
    if $value =~ m{\A/} || $value =~ m{\A~/} || $value =~ m{(^|/)\.\.(/|\z)} || $value =~ /\n/;
  $value =~ s{/+\z}{};
  return "$ENV{HOME}/$value";
}

sub decode_payload {
  my ($encoded) = @_;
  my $raw = eval { decode_base64($encoded) };
  fail(2, 'invalid command payload: not base64') unless defined $raw;
  fail(2, 'command payload is missing its final NUL byte') unless $raw =~ /\0\z/;
  my @fields = split /\0/, $raw, -1;
  pop @fields;
  fail(2, 'command payload needs a tree, a directory, a Python version, and a command')
    unless @fields >= 4;
  my $tree = shift @fields;
  my $relative_dir = shift @fields;
  my $python_version = shift @fields;
  my $argv = \@fields;
  $tree =~ s{\A~}{$ENV{HOME}};
  fail(2, "tree root is outside $base: $tree")
    unless $tree =~ m{\A/} && index($tree, "$base/") == 0;
  fail(2, "tree-relative directory is invalid: $relative_dir")
    if $relative_dir =~ m{\A/} || $relative_dir =~ m{(^|/)\.\.(/|\z)};
  if ($python_version ne '') {
    fail(2, "invalid CPython version: $python_version")
      unless $python_version =~ /\A3\.[0-9]+\.[0-9]+\z/;
  }
  fail(2, 'command is empty') unless @$argv && $argv->[0] ne '';
  return ($tree, $relative_dir, $python_version, $argv);
}

# Every request to stop arrives here first, so one handler records it and the loops watch it.
sub install_signal_handlers {
  $SIG{PIPE} = 'IGNORE';
  for my $number ($SIGTERM_NUMBER, 2, 1) {
    $SIG{$number == $SIGTERM_NUMBER ? 'TERM' : $number == 2 ? 'INT' : 'HUP'} = sub {
      $shutdown_signal = $number if !defined $shutdown_signal;
    };
  }
}

sub direct_children {
  my ($pid) = @_;
  local $! = 0;
  opendir my $tasks, "/proc/$pid/task" or do {
    return [] if $!{ENOENT} || $!{ESRCH};
    fail(2, "cannot list child tasks for process $pid: $!");
  };
  my %children;
  my @tasks = grep !/\A\.\.?\z/, readdir $tasks;
  fail(2, "cannot read child tasks for process $pid: $!") if $!;
  for my $task (@tasks) {
    if (open my $children_file, '<', "/proc/$pid/task/$task/children") {
      local $! = 0;
      my $line = <$children_file>;
      if (!defined($line) && $!) {
        next if $!{ENOENT} || $!{ESRCH};
        fail(2, "cannot read child list for process $pid task $task: $!");
      }
      $line //= '';
      $children{$_} = 1 for split ' ', $line;
    } elsif (!$!{ENOENT} && !$!{ESRCH}) {
      fail(2, "cannot read child list for process $pid task $task: $!");
    }
  }
  return [sort { $a <=> $b } keys %children];
}

sub descendant_pids {
  my ($root_pid) = @_;
  my @found;
  my @pending = ($root_pid);
  my %seen;
  while (@pending) {
    my $parent = pop @pending;
    next if $seen{$parent}++;
    my $children = direct_children($parent);
    push @found, @$children;
    push @pending, @$children;
  }
  return \@found;
}

# Reap exited children by pid: waitpid(-1) could take the command's status before the wait loop does.
sub reap_adopted_children {
  my ($command_pid) = @_;
  for my $pid (@{direct_children($$)}) {
    waitpid $pid, WNOHANG if $pid != $command_pid;
  }
}

sub command_line {
  my ($pid) = @_;
  open my $file, '<', "/proc/$pid/cmdline" or return 'exited';
  local $/;
  my $raw = <$file> // '';
  my @words = grep { length } split /\0/, $raw;
  return @words ? join(' ', @words) : 'zombie';
}

# Print nothing until the wait ends: a write to stderr fails once ssh is gone, and that must not
# stop the signals.
sub stop_descendants {
  my $deadline = time() + $STOP_WAIT_SECONDS;
  my $term_deadline = time() + $TERM_PHASE_SECONDS;
  while (1) {
    # Reap the adopted children that exited: a zombie keeps its /proc entry, so an unreaped one
    # would hold the wait until the deadline.
    waitpid $_, WNOHANG for @{direct_children($$)};
    my $pids = descendant_pids($$);
    return 0 unless @$pids;
    if (time() >= $deadline) {
      my @lines = map {
        "remote-exec: process $_ outlived the ${STOP_WAIT_SECONDS}s stop wait: " . command_line($_)
      } @$pids;
      print STDERR "$_\n" for @lines;
      return 1;
    }
    my $name = time() < $term_deadline ? 'TERM' : 'KILL';
    for my $pid (reverse @$pids) {
      kill $name, $pid;    # The process may have exited after it was listed.
    }
    select undef, undef, undef, 0.05;
  }
}

sub process_start_ticks {
  my ($pid) = @_;
  open my $file, '<', "/proc/$pid/stat" or return;
  local $/;
  my $stat = <$file>;
  if (!defined $stat) {
    $! = ESRCH unless $!;
    return;
  }
  if ($stat eq '') {
    $! = ESRCH;
    return;
  }
  # The fields after the parenthesised command name start at field 3, so field 22 is index 19.
  my @fields = split ' ', ($stat =~ s/.*\)//r);
  $! = ESRCH unless defined $fields[19];
  return $fields[19];
}

sub path_is_inside_tree {
  my ($path, $tree) = @_;
  $path =~ s/ \(deleted\)\z//;
  return $path eq $tree || index($path, "$tree/") == 0;
}

sub tree_activity_lock_path {
  my ($name) = @_;
  # Keep this lock file after tree removal: processes may already hold its inode open.
  return "$base/tree-locks/$name.lock";
}

# A run waits for the tree's activity lock. A claim does not wait: it gets 'locked' while another run holds the lock.
sub lock_tree_activity {
  my ($name, $wait) = @_;
  my $lock_dir = "$base/tree-locks";
  if (!-d $lock_dir) {
    mkdir $lock_dir, 0700 or fail(2, "cannot create tree activity lock directory $lock_dir: $!");
  }
  my $path = tree_activity_lock_path($name);
  sysopen my $handle, $path, O_RDWR | O_CREAT, 0600 or fail(2, "cannot open tree activity lock $path: $!");
  return $handle if flock $handle, LOCK_EX | ($wait ? 0 : LOCK_NB);
  return 'locked' if !$wait && ($!{EWOULDBLOCK} || $!{EAGAIN});
  fail(2, "cannot lock build host tree $name: $!");
}

# Returns a held handle when the lock is free, 'locked' when another run holds it, or undef when
# this tree predates per-tree activity locks.
sub try_lock_tree_activity {
  my ($name, $create) = @_;
  my $lock_dir = "$base/tree-locks";
  if ($create && !-d $lock_dir) {
    mkdir $lock_dir, 0700 or -d $lock_dir or fail(2, "cannot create tree activity lock directory $lock_dir: $!");
  }
  my $path = tree_activity_lock_path($name);
  return unless -e $path || -l $path;
  fail(2, "tree activity lock is not a regular file: $path") unless -f $path && !-l $path;
  sysopen my $handle, $path, O_RDWR or fail(2, "cannot open tree activity lock $path: $!");
  if (flock $handle, LOCK_EX | LOCK_NB) {
    return $handle;
  }
  return 'locked' if $!{EWOULDBLOCK} || $!{EAGAIN};
  fail(2, "cannot check tree activity lock $path: $!");
}

# The newest mtime and allocated bytes across the tree, including ignored build output and .git.
sub tree_metrics {
  my ($tree) = @_;
  my ($latest_mtime, $allocated_bytes) = (undef, 0);
  my %seen_inodes;
  my $find_warning = '';
  {
    local $SIG{__WARN__} = sub { $find_warning .= $_[0] };
    find(
      {
        no_chdir => 1,
        wanted => sub {
          my $path = $File::Find::name;
          my @stat = lstat $path;
          fail(2, "cannot inspect build host tree entry $path: $!") unless @stat;
          $latest_mtime = $stat[9] if !defined($latest_mtime) || $stat[9] > $latest_mtime;
          my $inode = "$stat[0]:$stat[1]";
          if (!$seen_inodes{$inode}++) {
            fail(2, "cannot inspect allocated size of build host tree entry $path") unless defined $stat[12];
            $allocated_bytes += $stat[12] * 512;
          }
        },
      },
      $tree,
    );
  }
  fail(2, "cannot scan build host tree $tree: $find_warning") if $find_warning ne '';
  fail(2, "cannot determine build host tree age: $tree has no entries") unless defined $latest_mtime;
  return ($latest_mtime, $allocated_bytes);
}

# A tree's last use is the epoch second when the runner last synced or ran in it. The sweep reads this record instead
# of walking the tree, so a sweep costs one small read per tree.
sub last_use_path {
  my ($name) = @_;
  return "$base/tree-last-use/$name";
}

# The recorded last use, or undef when the tree has no last-use record.
sub read_last_use {
  my ($name) = @_;
  my $path = last_use_path($name);
  return unless -e $path || -l $path;
  fail(2, "tree last-use record is not a regular file: $path") unless -f $path && !-l $path;
  open my $file, '<', $path or fail(2, "cannot read tree last-use record $path: $!");
  my $text = <$file>;
  close $file or fail(2, "cannot close tree last-use record $path: $!");
  fail(2, "tree last-use record is invalid: $path") unless defined $text && $text =~ /\A([0-9]+)\n\z/;
  return 0 + $1;
}

# Replaces the tree's last-use record in one rename, so a concurrent sweep reads either the old record or the new one.
sub write_last_use {
  my ($name, $epoch) = @_;
  my $dir = "$base/tree-last-use";
  mkdir $dir, 0700 or -d $dir or fail(2, "cannot create tree last-use directory $dir: $!");
  my $path = last_use_path($name);
  my $temp = "$path.tmp.$$";
  sysopen my $file, $temp, O_WRONLY | O_CREAT | O_TRUNC, 0600
    or fail(2, "cannot write tree last-use record $temp: $!");
  my $written = print {$file} "$epoch\n";
  close($file) && $written or fail(2, "cannot write tree last-use record $temp: $!");
  rename $temp, $path or fail(2, "cannot move tree last-use record into place at $path: $!");
}

# The tree's last use. A tree without a last-use record takes its content age once. A real sweep records that age,
# so the next sweep reads the record instead of walking the tree.
sub tree_last_use {
  my ($name, $tree, $dry_run) = @_;
  my $recorded = read_last_use($name);
  return $recorded if defined $recorded;
  my ($content_mtime) = tree_metrics($tree);
  write_last_use($name, $content_mtime) unless $dry_run;
  return $content_mtime;
}

# Removes a tree's owner record and last-use record, each when present.
sub forget_tree_records {
  my ($name, $owner_path) = @_;
  for my $path ($owner_path, last_use_path($name)) {
    next unless -e $path || -l $path;
    unlink $path or fail(2, "cannot remove $path: $!");
  }
}

sub tree_is_dirty {
  my ($tree) = @_;
  return 0 unless -e "$tree/.git" || -l "$tree/.git";
  local $ENV{GIT_OPTIONAL_LOCKS} = 0;
  open my $git, '-|', 'git', '-C', $tree, 'status', '--porcelain', '--untracked-files=all'
    or fail(2, "cannot check Git status in build host tree $tree: $!");
  local $/;
  my $status = <$git> // '';
  close $git or fail(2, "Git status failed in build host tree $tree: $!");
  return $status ne '';
}

# The caller compares an immediate-removal candidate with its local root. Rebuild that listing's digest under the owner
# lock before removal, so an entry added or changed between the two ssh calls keeps the tree. The caller's listing
# hashes the regular files of a live root and lists every entry without a hash for a gone root; $hashed says which
# one this is. The entries are the listing lines of --sweep-list, whose last line is the completion line "C - ".
sub tree_entry_listing {
  my ($tree, $hashed) = @_;
  fail(2, "cannot check the closed tree listing without a Git repository in $tree")
    unless -e "$tree/.git" || -l "$tree/.git";
  local $ENV{GIT_OPTIONAL_LOCKS} = 0;
  open my $git, '-|', 'git', '-C', $tree, 'status', '--porcelain', '-z', '--untracked-files=all', '--no-renames'
    or fail(2, "cannot list closed-tree entries in $tree: $!");
  binmode $git;
  local $/ = "\0";
  my @entries;
  while (my $entry = <$git>) {
    chop $entry;
    fail(2, "Git returned a malformed closed-tree entry for $tree")
      unless length($entry) >= 4 && substr($entry, 2, 1) eq ' ';
    my $code = substr($entry, 0, 2);
    my $path = substr($entry, 3);
    next if $code =~ /D/;
    my $encoded_path = encode_base64($path, '');
    if (!$hashed || -l "$tree/$path" || (-e "$tree/$path" && !-f "$tree/$path")) {
      push @entries, "U - $encoded_path";
      next;
    }
    my $sha = Digest::SHA->new(256);
    if (open my $file, '<', "$tree/$path") {
      binmode $file;
      $sha->addfile($file);
      close $file or fail(2, "cannot close closed-tree entry $tree/$path: $!");
      push @entries, 'H ' . $sha->hexdigest . " $encoded_path";
    } else {
      push @entries, "U - $encoded_path";
    }
  }
  close $git or fail(2, "Git status failed in closed build host tree $tree: $!");
  push @entries, 'C - ';
  return @entries;
}

sub tree_entry_listing_digest {
  my ($tree, $hashed) = @_;
  return sha256_hex(join "\n", tree_entry_listing($tree, $hashed));
}

# The mode-0700 base keeps another unprivileged uid out of a tree. Scan visible processes for references to it.
sub process_uses_tree {
  my ($tree, $ignored_cmdline_pids) = @_;
  local $! = 0;
  opendir my $proc, '/proc' or fail(2, "cannot list /proc while checking $tree: $!");
  my @entries = readdir $proc;
  fail(2, "cannot read /proc while checking $tree: $!") if $!;
  for my $entry (grep { /\A[0-9]+\z/ } @entries) {
    my $pid = 0 + $entry;
    my @proc_stat = stat "/proc/$pid";
    if (!@proc_stat) {
      next if $!{ENOENT} || $!{ESRCH} || $!{EACCES};
      fail(2, "cannot inspect process $pid while checking $tree: $!");
    }
    for my $name (qw(cwd exe)) {
      my $path = readlink "/proc/$pid/$name";
      if (!defined $path) {
        next if $!{ENOENT} || $!{ESRCH} || $!{EACCES};
        fail(2, "cannot inspect process $pid $name while checking $tree: $!");
      }
      return { pid => $pid, kind => $name } if path_is_inside_tree($path, $tree);
    }
    local $! = 0;
    if (opendir my $fds, "/proc/$pid/fd") {
      $! = 0;
      my @fd_entries = grep { /\A[0-9]+\z/ } readdir $fds;
      if ($!) {
        next if $!{ENOENT} || $!{ESRCH};
        fail(2, "cannot read process $pid file descriptors while checking $tree: $!");
      }
      for my $fd (@fd_entries) {
        my $path = readlink "/proc/$pid/fd/$fd";
        if (!defined $path) {
          next if $!{ENOENT} || $!{ESRCH} || $!{EACCES};
          fail(2, "cannot inspect process $pid file descriptor $fd while checking $tree: $!");
        }
        return { pid => $pid, kind => "fd/$fd" } if path_is_inside_tree($path, $tree);
      }
    } elsif (!$!{ENOENT} && !$!{ESRCH} && !$!{EACCES}) {
      fail(2, "cannot inspect process $pid file descriptors while checking $tree: $!");
    }
    next if $ignored_cmdline_pids->{$pid};
    if (open my $cmdline, '<', "/proc/$pid/cmdline") {
      local $/;
      my $command = <$cmdline> // '';
      # The driver receives the absolute --run-tree path; a home-relative suffix can name another checkout.
      return { pid => $pid, kind => 'cmdline' } if index($command, $tree) >= 0;
    } else {
      next if $!{ENOENT} || $!{ESRCH} || $!{EACCES};
      fail(2, "cannot read process $pid command line while checking $tree: $!");
    }
  }
  return;
}

# Serializes every change to an owner record and its tree. The pre-sync check changes neither. Without a deadline (epoch
# seconds) the wait is unbounded. With one, the wait ends at the deadline and the result is undef when the lock stayed
# held to it; the first attempt does not wait, so a free lock is taken even past the deadline.
sub lock_tree_owners {
  my ($deadline) = @_;
  my $path = "$base/tree-owners.lock";
  sysopen my $handle, $path, O_RDWR | O_CREAT, 0600 or fail(2, "cannot open the tree owner lock $path: $!");
  while (!flock($handle, LOCK_EX | (defined $deadline ? LOCK_NB : 0))) {
    fail(2, "cannot lock the tree owners at $path: $!") unless defined $deadline && ($!{EWOULDBLOCK} || $!{EAGAIN});
    my $left = $deadline - time();
    return undef if $left <= 0;
    select(undef, undef, undef, $left < $OWNER_LOCK_POLL_SECONDS ? $left : $OWNER_LOCK_POLL_SECONDS);
  }
  return $handle;
}

# The tree's name and the state owner's uid, once the caller host and the tree's place under the trees directory
# and the state directory's mode are checked. Every tree mode starts here.
sub tree_request {
  my ($caller_host, $requested_tree) = @_;
  fail(2, "invalid caller host: $caller_host") unless $caller_host =~ /\A[A-Za-z0-9._-]+\z/;
  my $trees_root = abs_path("$base/trees");
  fail(2, "cannot resolve build tree directory $base/trees: $!") unless defined $trees_root;
  my ($requested_parent, $name) = $requested_tree =~ m{\A(.+)/([A-Za-z0-9._-]+)\z};
  fail(2, "refusing to operate on a path outside the build host trees: $requested_tree") unless defined $name;
  my $canonical_parent = abs_path($requested_parent);
  fail(2, "cannot resolve build tree parent $requested_parent: $!") unless defined $canonical_parent;
  fail(2, "refusing to operate on a path outside the build host trees: $requested_tree")
    unless $canonical_parent eq $trees_root;

  my @base_stat = stat $base;
  fail(2, "cannot inspect remote-run state directory $base: $!") unless @base_stat;
  fail(2, "remote-run state directory must be private (mode 0700): $base") if $base_stat[2] & 0077;
  return ($name, $base_stat[4]);
}

# The record's caller host, local root, and format. A path-only record is the legacy format.
sub read_owner_record {
  my ($owner_path) = @_;
  fail(2, "tree owner record is missing or is a symlink: $owner_path") unless -f $owner_path && !-l $owner_path;
  open my $owner_file, '<', $owner_path or fail(2, "cannot read tree owner record $owner_path: $!");
  my $owner;
  {
    local $/;
    $owner = <$owner_file> // '';
  }
  $owner =~ s/\n\z//;
  if ($owner =~ /\A(\/[^\n]*)\z/) {
    return (undef, $1, 'legacy');
  }
  my ($recorded_host, $root) = $owner =~ /\Ahost=([A-Za-z0-9._-]+)\nroot=(\/[^\n]*)\z/;
  fail(2, "tree owner record is invalid: $owner_path") unless defined $recorded_host;
  return ($recorded_host, $root, 'current');
}

# The tree at $requested_tree, or nothing when no entry is there. A symlink, a non-directory, or a tree the state
# owner does not own is an error.
sub present_tree {
  my ($requested_tree, $name, $base_uid) = @_;
  return unless -e $requested_tree || -l $requested_tree;
  fail(2, "build host tree is not a directory or is a symlink: $requested_tree")
    unless -d $requested_tree && !-l $requested_tree;
  my $tree = abs_path($requested_tree);
  fail(2, "cannot resolve build host tree $requested_tree: $!") unless defined $tree;
  my $trees_root = abs_path("$base/trees");
  fail(2, "refusing to operate on a path outside the build host trees: $requested_tree")
    unless $tree eq "$trees_root/$name";
  my @tree_stat = stat $tree;
  fail(2, "cannot inspect build host tree $tree: $!") unless @tree_stat;
  fail(2, "build host tree $tree is not owned by the remote-run state owner") unless $tree_stat[4] == $base_uid;
  return ($tree, $tree_stat[4]);
}

sub write_owner_record {
  my ($owner_path, $caller_host, $root) = @_;
  sysopen my $file, $owner_path, O_WRONLY | O_CREAT | O_TRUNC, 0644
    or fail(2, "cannot write tree owner record $owner_path: $!");
  my $written = print {$file} "host=$caller_host\nroot=$root\n";
  return if $written && close $file;
  fail_claim($owner_path, "cannot write tree owner record $owner_path: $!");
}

# Removes the record that a failed claim wrote, then fails with $message.
sub fail_claim {
  my ($owner_path, $message) = @_;
  unlink $owner_path or fail(2, "$message; cannot remove the record $owner_path: $!");
  fail(2, $message);
}

sub check_tree_before_sync {
  my ($caller_host, $requested_tree, $encoded_root) = @_;
  my ($name, $base_uid) = tree_request($caller_host, $requested_tree);
  my $owner_lock = lock_tree_owners();
  my $root = decode_base64($encoded_root // '');
  fail(2, "the local root of build host tree $name is not an absolute path") unless $root =~ m{\A/[^\n]*\z};
  my $owner_path = "$base/tree-owners/$name";
  if (!-e $owner_path && !-l $owner_path) {
    my ($tree) = present_tree($requested_tree, $name, $base_uid);
    return 'absent' unless defined $tree;
    fail(2, "build host tree $name exists without an owner record");
  }
  my ($recorded_host, $recorded_root, $format) = read_owner_record($owner_path);
  if ($format eq 'legacy') {
    fail(2, "tree $name has a legacy owner record for a different local directory") unless $root eq $recorded_root;
  } else {
    fail(2, "tree $name belongs to caller host $recorded_host, not $caller_host") unless $recorded_host eq $caller_host;
    fail(2, "tree $name belongs to local directory $recorded_root, not $root") unless $recorded_root eq $root;
  }
  my ($tree) = present_tree($requested_tree, $name, $base_uid);
  return 'absent' unless defined $tree;
  my $activity_lock = try_lock_tree_activity($name, 1);
  return 'kept-locked' if defined($activity_lock) && !ref($activity_lock);
  my $process = process_uses_tree($tree, { $$ => 1, getppid() => 1 });
  return "kept-in-use:$process->{pid}:$process->{kind}" if defined $process;
  return 'ready';
}

# Removes the tree, then its owner record and last-use record. A failed removal leaves all of them in place.
sub remove_tree_and_record {
  my ($name, $tree, $owner_path) = @_;
  my $errors = [];
  remove_tree($tree, { error => \$errors });
  if (@$errors || -e $tree) {
    my @details = map { my ($path, $message) = %$_; "$path: $message" } @$errors;
    push @details, "$tree still exists" if -e $tree;
    fail(2, "cannot remove build host tree $tree: " . join('; ', @details));
  }
  forget_tree_records($name, $owner_path);
}

# One owner record's sweep, decided under the owner lock. A current gone-root or closed-task tree is removed at once
# only when its checked entry-list digest still matches; every other tree is removed once its last use is older than
# the retention age. Each removal passes the activity-lock and process checks, and this sweep never stops a process.
# A missing tree drops its record whatever the root state, because no tree is then shared.
sub sweep_build_tree {
  my ($caller_host, $requested_tree, $root_state, $retention_days, $dry_run, $listing_digest, $lock_deadline) = @_;
  fail(2, "the recorded local directory must be live, closed or gone: $root_state")
    unless $root_state =~ /\A(?:live|closed|gone)\z/;
  fail(2, "tree retention age must be a positive whole number of days: $retention_days")
    unless $retention_days =~ /\A[1-9][0-9]*\z/;
  $dry_run = 0 unless defined $dry_run;
  fail(2, "dry-run must be 0 or 1: $dry_run") unless $dry_run =~ /\A[01]\z/;
  fail(2, 'tree listing digest must be a SHA-256 digest or -')
    unless defined($listing_digest) && $listing_digest =~ /\A(?:[0-9a-f]{64}|-)\z/;
  my ($name, $base_uid) = tree_request($caller_host, $requested_tree);
  my $lock = lock_tree_owners($lock_deadline);
  return 'lock-held' unless defined $lock;
  my $owner_path = "$base/tree-owners/$name";
  my $owner_format = 'none';
  if (-e $owner_path || -l $owner_path) {
    my ($recorded_host, undef, $format) = read_owner_record($owner_path);
    return 'kept-foreign' if $format eq 'current' && $recorded_host ne $caller_host;
    $owner_format = $format;
  }
  my ($tree, $tree_uid) = present_tree($requested_tree, $name, $base_uid);
  if (!defined $tree) {
    return 'absent' if $owner_format eq 'none';
    return 'would-drop' if $dry_run;
    forget_tree_records($name, $owner_path);
    return 'dropped';
  }
  my $activity_lock = try_lock_tree_activity($name, !$dry_run);
  return 'kept-locked' if defined($activity_lock) && !ref($activity_lock);
  my $ignored_cmdline_pids = { $$ => 1, getppid() => 1 };

  # The caller's listing for a closed root hashes the tree's files, and for a gone root lists them without a hash. This
  # host does not look at the caller's local root, which it may not have.
  if ($owner_format eq 'current' && $root_state ne 'live') {
    my $process = process_uses_tree($tree, $ignored_cmdline_pids);
    return "kept-in-use:$process->{pid}:$process->{kind}" if defined $process;
    fail(2, 'an immediate removal requires a checked tree listing digest') if $listing_digest eq '-';
    return 'kept-changed'
      if tree_entry_listing_digest($tree, $root_state ne 'gone') ne $listing_digest;
    if ($dry_run) {
      my (undef, $bytes) = tree_metrics($tree);
      return "would-remove-gone:$bytes";
    }
    my $bench_lock = lock_bench(time()) or return 'kept-bench';
    my $removal_lock = room_removal_lock($base, LOCK_EX);
    remove_tree_and_record($name, $tree, $owner_path);
    return 'removed-gone';
  }

  my $last_use = tree_last_use($name, $tree, $dry_run);
  return 'kept-young' if time() - $last_use < $retention_days * 86400;
  return 'kept-dirty' if tree_is_dirty($tree);
  my $process = process_uses_tree($tree, $ignored_cmdline_pids);
  return "kept-in-use:$process->{pid}:$process->{kind}" if defined $process;
  my (undef, $bytes) = tree_metrics($tree);
  return "would-remove-age:$bytes" if $dry_run;
  my $bench_lock = lock_bench(time()) or return 'kept-bench';
  my $removal_lock = room_removal_lock($base, LOCK_EX);
  remove_tree_and_record($name, $tree, $owner_path);
  return "removed-age:$bytes";
}

# A caller host's claim on $requested_tree for its local root, under the owner lock. The record is written before the
# tree is created, so a claim that stops between the two leaves a record the sweep drops, never a tree without its
# record. A tree that exists is accepted only with the record of this same claim.
sub claim_build_tree {
  my ($caller_host, $requested_tree, $encoded_root) = @_;
  my ($name, $base_uid) = tree_request($caller_host, $requested_tree);
  my $root = decode_base64($encoded_root);
  fail(2, "the local root of build host tree $name is not an absolute path") unless $root =~ m{\A/[^\n]*\z};
  my $lock = lock_tree_owners();
  my $owner_path = "$base/tree-owners/$name";
  my $recorded = -e $owner_path || -l $owner_path;
  my $upgrade_legacy = 0;
  if ($recorded) {
    my ($recorded_host, $recorded_root, $format) = read_owner_record($owner_path);
    if ($format eq 'legacy') {
      fail(2, "tree $name belongs to legacy local directory $recorded_root; this claim is local directory $root")
        unless $recorded_root eq $root;
      $upgrade_legacy = 1;
    } else {
      fail(2, "tree $name belongs to caller host $recorded_host at $recorded_root; "
          . "this claim is caller host $caller_host at $root")
        unless $recorded_host eq $caller_host && $recorded_root eq $root;
    }
  }
  my $activity_lock = lock_tree_activity($name, 0);
  fail(2, "build host tree $name: its activity lock is held") unless ref $activity_lock;
  my ($tree) = present_tree($requested_tree, $name, $base_uid);
  if (defined $tree) {
    fail(2, "build host tree $name exists without an owner record") unless $recorded;
    write_owner_record($owner_path, $caller_host, $root) if $upgrade_legacy;
  } else {
    write_owner_record($owner_path, $caller_host, $root) if !$recorded || $upgrade_legacy;
    mkdir $requested_tree, 0777 or fail_claim($owner_path, "cannot create build host tree $requested_tree: $!");
  }
  write_last_use($name, now_seconds());
}

# True when the run has lost its caller: the SSH output channel closed, or, in a namespaced run, the outer runner
# released its lock.
sub caller_output_channel_closed {
  return 1 if $outer_lock && flock $outer_lock, LOCK_SH | LOCK_NB;
  my $poll = IO::Poll->new();
  $poll->mask(\*STDOUT, POLLOUT);
  my $ready = $poll->poll(0);
  if ($ready < 0) {
    return 0 if $!{EINTR};
    fail(2, "cannot check the caller output channel: $!");
  }
  return ($poll->events(\*STDOUT) & (POLLERR | POLLHUP | POLLNVAL)) != 0;
}

# A descendant that outlived its remote-exec keeps the TMPDIR it was started with.
sub temp_dir_in_use {
  my ($path) = @_;
  my $marker = "TMPDIR=$path\0";
  for my $environ (glob '/proc/[0-9]*/environ') {
    if (open my $file, '<', $environ) {
      local $/;
      my $environ_text = <$file> // '';
      return 1 if index($environ_text, $marker) >= 0;
    }
  }
  return 0;
}

# Only the host's own PID namespace removes them: /proc in a child namespace hides the owners of other runs' live
# directories, which /dev/shm still shows. 4026531836 is the inode of the host's own PID namespace.
sub remove_stale_temp_dirs {
  return if (readlink('/proc/self/ns/pid') // '') ne 'pid:[4026531836]';
  for my $entry (glob "$TEMP_ROOT$TEMP_PREFIX*") {
    next unless -d $entry && -o $entry;
    my ($owner_pid, $owner_start) = $entry =~ m{\A\Q$TEMP_ROOT$TEMP_PREFIX\E([0-9a-f]+)-([0-9a-f]+)\z} or next;
    my $start_ticks = process_start_ticks(hex $owner_pid);
    next if defined $start_ticks && sprintf('%x', $start_ticks) eq $owner_start;
    next if temp_dir_in_use($entry);
    rmtree $entry;    # A concurrent remote-exec may have removed it first.
  }
}

sub create_temp_dir {
  my $path = sprintf '%s%s%x-%x', $TEMP_ROOT, $TEMP_PREFIX, $$, process_start_ticks($$);
  fail(2, "cannot create the command's temp directory $path: $!") unless mkdir $path, 0700;
  return $path;
}

sub acquire_slot {
  my ($wait_started) = @_;
  my @handles;
  for my $index (1 .. $SLOT_COUNT) {
    my $path = "$base/slots/slot-$index.lock";
    fail(2, "build slot is missing: $path; run setup") unless -f $path;
    if (sysopen my $handle, $path, O_RDWR) {
      push @handles, $handle;
    } else {
      fail(2, "cannot open the build slot $path: $!");
    }
  }
  my $warned;
  while (!defined $shutdown_signal) {
    if (caller_output_channel_closed()) {
      $shutdown_signal = $SIGTERM_NUMBER;
      last;
    }
    for my $handle (@handles) {
      next unless flock $handle, LOCK_EX | LOCK_NB;
      my $acquired_at = monotonic();
      my $waited = $acquired_at - $wait_started;
      if (!$warned && $waited > $SLOT_WARN_AFTER_SECONDS) {
        print STDERR "remote-exec: waiting for a build slot\n";
        $warned = 1;
      }
      # The pre-land check sums these lines to tell slot wait from check time (land/pre_land.rs).
      printf STDERR "remote-exec: build slot acquired after %.1f s\n", $waited if $warned || $waited >= 0.5;
      close $_ for grep { $_ != $handle } @handles;
      return ($handle, $waited, $acquired_at);
    }
    if (!$warned && monotonic() - $wait_started > $SLOT_WARN_AFTER_SECONDS) {
      print STDERR "remote-exec: waiting for a build slot\n";
      $warned = 1;
    }
    select undef, undef, undef, $SLOT_POLL_SECONDS;
  }
  close $_ for @handles;
  return (undef, monotonic() - $wait_started, 0);
}

sub release_slot {
  my ($handle, $started_at, $wait_seconds, $acquired_at, $argv) = @_;
  my $released_at;
  if (flock $handle, LOCK_UN) {
    $released_at = monotonic();
  }
  close $handle;
  return unless defined $released_at;
  my $path = "$base/slot-waits.log";
  if (sysopen my $log, $path, O_WRONLY | O_CREAT | O_APPEND, 0600) {
    my $timestamp = strftime('%Y-%m-%dT%H:%M:%S', gmtime $started_at)
      . sprintf('.%03dZ', ($started_at - int($started_at)) * 1000);
    my @words = grep { defined } @$argv;
    my $command_words = join ' ',
      map { /\A[A-Za-z0-9_@%+=:,.\/-]+\z/ ? $_ : "'$_'" } @words[0 .. ($#words > 2 ? 2 : $#words)];
    flock $log, LOCK_EX;
    print $log "$timestamp\t" . sprintf('%.3f', $wait_seconds) . "\t"
      . sprintf('%.3f', $released_at - $acquired_at) . "\t$command_words\n";
    close $log;
  } else {
    print STDERR "remote-exec: cannot append to the slot wait log $path: $!\n";
  }
}

sub build_environment {
  my ($python_version, $temp_dir) = @_;
  my %env = %ENV;
  # bash 5.2 reads /etc/bash.bashrc and ~/.bashrc instead of BASH_ENV for a non-interactive `-c`
  # shell when SSH_CLIENT or SSH2_CLIENT is set and the shell level is below 2. The ssh session
  # sets SHLVL=0, so keeping these variables makes every nested `bash -c` ignore BASH_ENV.
  delete @env{qw(SSH_CLIENT SSH2_CLIENT)};
  $env{CARGO_HOME} = "$base/cargo";
  $env{RUSTUP_HOME} = "$base/rustup";
  $env{UV_CACHE_DIR} = "$base/cache/uv";
  $env{UV_PYTHON_INSTALL_DIR} = "$base/python";
  $env{PATH} = join ':', "$base/node/bin", "$base/bin", "$base/cargo/bin",
    "$ENV{HOME}/.local/go/bin", "$ENV{HOME}/.pixi/bin", "$ENV{HOME}/.local/bin", $env{PATH};
  $env{UV_PYTHON} = $python_version if $python_version ne '';
  $env{TMPDIR} = $temp_dir;
  # Marks the command's environment as this runner's execution endpoint, so a script that must not run
  # on a caller host — dev/readme-screenshots/capture.sh — can tell the two apart.
  $env{REMOTE_RUN_EXEC} = '1';
  return \%env;
}

# The kernel's Landlock ABI version, or undef when the version query fails, as on a kernel without Landlock.
sub landlock_abi {
  my $ret = syscall($LANDLOCK_CREATE_RULESET, 0, 0, $LANDLOCK_CREATE_RULESET_VERSION);
  return $ret if $ret >= 0;
  return undef;
}

# Decides once per run whether the command children get the signal scope. The runner calls this before it forks any
# command child, so every child inherits the decision.
sub signal_scope_on {
  return $signal_scope_on if defined $signal_scope_on;
  my $abi = landlock_abi();
  $signal_scope_on = defined $abi && $abi >= $LANDLOCK_SIGNAL_ABI ? 1 : 0;
  return $signal_scope_on;
}

# Loads the sibling file of this program's content digest, <name>.<module>.pl, into this package.
sub load_module {
  my ($module) = @_;
  (my $path = abs_path($0)) =~ s/\.pl\z/.$module.pl/;
  do $path or fail(2, "cannot load the $module module $path: " . ($@ || $!));
}

# For a run without the signal scope: true when it can take the PID-namespace form. Otherwise the line on stderr says
# that the run is unprotected and why.
sub namespace_form_available {
  load_module('namespace');
  my $refusal = namespace_refusal();
  return 1 unless defined $refusal;
  my $abi = landlock_abi();
  my $why = defined $abi ? "Landlock ABI $abi is below $LANDLOCK_SIGNAL_ABI" : 'this kernel has no Landlock';
  print STDERR "remote-exec: the signal scope is off: $why, and no PID namespace: $refusal\n";
  return 0;
}

# The protection that a command run takes on this host: signal-scope, pid-namespace or unprotected. A run takes its
# form from here, and the host choice asks for it with --protection-form (build-hosts.sh).
sub protection_form {
  return 'signal-scope' if signal_scope_on();
  return namespace_form_available() ? 'pid-namespace' : 'unprotected';
}

# Applies the signal scope to the calling process. Only a command child calls this: the restriction cannot be lifted,
# so the runner itself never does. A kernel that reported ABI $LANDLOCK_SIGNAL_ABI or later must enforce the scope, so
# a failure stops the child rather than run its command unguarded.
sub apply_signal_scope {
  return unless signal_scope_on();
  my $attr = pack('QQQ', 0, 0, $LANDLOCK_SCOPE_SIGNAL);
  my $ruleset = syscall($LANDLOCK_CREATE_RULESET, $attr, length $attr, 0);
  fail(2, "landlock_create_ruleset failed: $!") if $ruleset < 0;
  my ($machine) = (uname())[4];
  my $number = $PRCTL_SYSCALL{$machine};
  fail(2, "no prctl syscall number for $machine") unless defined $number;
  syscall($number, $PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
    or fail(2, "prctl(NO_NEW_PRIVS) failed: $!");
  syscall($LANDLOCK_RESTRICT_SELF, $ruleset, 0) == 0
    or fail(2, "landlock_restrict_self failed: $!");
}

# Raises the OOM score of the calling command child, which everything it starts inherits. The runner itself keeps its
# value, so that it can still stop the command and remove its temporary directory. A failed write stops the child before
# it runs $label.
sub raise_oom_score {
  my ($label) = @_;
  my $path = '/proc/self/oom_score_adj';
  my $file;
  my $written = open($file, '>', $path) && print({$file} "$COMMAND_OOM_SCORE_ADJ\n") && close($file);
  fail(2, "cannot raise oom_score_adj to $COMMAND_OOM_SCORE_ADJ, so $label did not start: $path: $!") unless $written;
}

# Runs one command under the signal scope and returns its standard output; its standard error goes to /dev/null, as
# the query this replaces sent it. The scope's own failure stays on the runner's stderr.
sub scoped_capture {
  my ($env, @argv) = @_;
  pipe(my $reader, my $writer) or fail(2, "cannot pipe for $argv[0]: $!");
  my $pid = fork();
  fail(2, "cannot fork $argv[0]: $!") unless defined $pid;
  if ($pid == 0) {
    close $reader;
    open(STDOUT, '>&', $writer) or exit 127;
    close $writer;
    %ENV = %$env;
    join_memory_limit();
    raise_oom_score($argv[0]);
    apply_signal_scope();
    open(STDERR, '>', '/dev/null');
    exec @argv or exit 127;
  }
  close $writer;
  local $/;
  my $output = <$reader>;
  close $reader;
  waitpid($pid, 0) == $pid or fail(2, "cannot wait for $argv[0]: $!");
  return $output // '';
}

sub run_step {
  my ($env, $cwd, $label, @argv) = @_;
  my $pid = fork();
  fail(2, "cannot fork the $label step: $!") unless defined $pid;
  if ($pid == 0) {
    chdir $cwd or fail(2, "the $label step cannot enter $cwd: $!");
    %ENV = %$env;
    join_memory_limit();
    raise_oom_score("the $label step");
    apply_signal_scope();
    exec @argv or fail(127, "cannot start the $label step: $!");
  }
  while (1) {
    my $waited = waitpid($pid, WNOHANG);
    last if $waited == $pid;
    if ($waited < 0) {
      next if $!{EINTR};
      fail(2, "cannot wait for the $label step: $!");
    }
    if (defined $shutdown_signal || caller_output_channel_closed()) {
      $shutdown_signal = $SIGTERM_NUMBER if !defined $shutdown_signal;
      $descendant_stop_failed ||= stop_descendants();
      return;
    }
    select undef, undef, undef, 0.1;
  }
  if (defined $shutdown_signal) {
    $descendant_stop_failed ||= stop_descendants();
    return;
  }
  my $status = $?;
  return if check_memory_limit();
  fail($status >> 8 ? $status >> 8 : 2, "the $label step failed with status $status")
    if $status != 0;
  return;
}

sub check_memory_limit {
  $memory_limit_hit ||= memory_limit_reached();
  return $memory_limit_hit;
}

# After a namespaced run: the run's exit status when it reached its memory limit, else undef. The namespace's processes
# can still be ending, so this waits for them before the caller removes TMPDIR.
sub memory_limit_status {
  return unless check_memory_limit();
  $descendant_stop_failed ||= stop_descendants();
  return $descendant_stop_failed ? 2 : $MEMORY_LIMIT_STATUS;
}

# The run's exit status when it must end before the next step starts, else undef.
sub early_exit_status {
  return unless $memory_limit_hit || defined $shutdown_signal;
  return 2 if $descendant_stop_failed;
  return $memory_limit_hit ? $MEMORY_LIMIT_STATUS : 128 + $shutdown_signal;
}

# Install node_modules once: the lockfile says the tree needs them, and the upload leaves a remote
# node_modules in place because the local one is ignored.
sub install_node_modules {
  my ($env, $tree) = @_;
  return unless -f "$tree/package-lock.json" && !-d "$tree/node_modules";
  run_step($env, $tree, 'node_modules install',
    "$base/node/bin/npm", 'install', '--no-audit', '--no-fund', '--no-progress');
}

sub quoted_list {
  my ($text) = @_;
  return map { s/\A"|"\z//gr } grep { length } split /[,\s]+/, $text;
}

# Read a rust-toolchain.toml's channel, components, and targets. The file's shape is one
# [toolchain] table with quoted string values and a possibly multiline targets array.
sub read_toolchain_file {
  my ($path) = @_;
  open my $file, '<', $path or return;
  my $text = do { local $/; <$file> };
  my ($channel) = $text =~ /^\s*channel\s*=\s*"([^"]+)"/m;
  my ($targets_text) = $text =~ /^\s*targets\s*=\s*\[(.*?)]/ms;
  my ($components_text) = $text =~ /^\s*components\s*=\s*\[(.*?)]/ms;
  return unless defined $channel;
  return ($channel, [quoted_list($targets_text // '')], [quoted_list($components_text // '')]);
}

sub toolchain_is_installed {
  my ($env, $channel) = @_;
  my %capture_env = (%ENV, RUSTUP_HOME => $env->{RUSTUP_HOME});
  my $list = scoped_capture(\%capture_env, "$base/cargo/bin/rustup", 'toolchain', 'list');
  return $list =~ /^\Q$channel\E\s/m;
}

# A missing channel installs with its minimal profile plus the file's components and targets, the
# same set rustup itself installs when it reads a rust-toolchain.toml. An installed channel gets
# only its listed targets topped up.
sub install_toolchain {
  my ($env, $tree, $cwd) = @_;
  my ($file, $directory);
  for my $candidate ($cwd, $tree) {
    my $path = "$candidate/rust-toolchain.toml";
    if (-f $path) {
      ($file, $directory) = ($path, $candidate);
      last;
    }
  }
  return unless defined $file;
  my ($channel, $targets, $components) = read_toolchain_file($file);
  return unless defined $channel;
  my @add = map { ('--target', $_) } @$targets;
  my @components = map { ('--component', $_) } @$components;
  if (!toolchain_is_installed($env, $channel)) {
    run_step($env, $directory, "rustup toolchain install for $file",
      "$base/cargo/bin/rustup", 'toolchain', 'install', $channel, '--profile', 'minimal',
      @components, @add);
    return;
  }
  return unless @$targets;
  run_step($env, $directory, "rustup target add for $file",
    "$base/cargo/bin/rustup", 'target', 'add', '--toolchain', $channel, @$targets);
}

sub cargo_capable {
  my ($argv) = @_;
  return ($argv->[1] // '') ne 'fmt' if $argv->[0] eq 'cargo';
  # A command that names --cargo-build builds through cargo under its own interpreter (pre-land-legs.mjs): it takes a
  # slot and sccache like cargo itself, while the command's own word stays the interpreter's.
  return 1 if grep { $_ eq '--cargo-build' } @$argv;
  return $argv->[0] eq 'uv' && @$argv > 1 && ($argv->[1] eq 'run' || $argv->[1] eq 'sync');
}

sub main {
  if (@ARGV && $ARGV[0] eq '--check-tree') {
    fail(2, 'usage: remote-exec --check-tree <caller host> <tree path> <base64 local root>') unless @ARGV == 4;
    shift @ARGV;
    install_signal_handlers();
    $base = resolve_base();
    my $outcome = check_tree_before_sync(@ARGV);
    print "$outcome\n";
    return 0;
  }
  if (@ARGV && $ARGV[0] =~ /\A--sweep-(?:state|list|batch)\z/) {
    my $mode = shift @ARGV;
    fail(2, 'usage: remote-exec --sweep-state') if $mode eq '--sweep-state' && @ARGV;
    fail(2, 'usage: remote-exec --sweep-list <caller host> <budget seconds> <dry-run 0|1>')
      if $mode eq '--sweep-list' && @ARGV != 3;
    fail(2, 'usage: remote-exec --sweep-batch <caller host> <budget seconds> <retention days> <dry-run 0|1>')
      if $mode eq '--sweep-batch' && @ARGV != 4;
    install_signal_handlers();
    $base = resolve_base();
    load_module('sweep');
    load_module('room');
    if ($mode eq '--sweep-state') {
      sweep_state();
    } elsif ($mode eq '--sweep-list') {
      sweep_list(@ARGV);
    } else {
      sweep_batch(@ARGV);
    }
    return 0;
  }
  if (@ARGV && $ARGV[0] eq '--make-room') {
    fail(2, 'usage: remote-exec --make-room <caller> <floor KiB> <own tree or -> <mode> <budget seconds> '
        . '<budget or unbounded owner lock wait>')
      unless @ARGV == 7;
    shift @ARGV;
    install_signal_handlers();
    $base = resolve_base();
    load_module('room');
    make_room($base, @ARGV);
    return 0;
  }
  if (@ARGV == 1 && $ARGV[0] eq '--protection-form') {
    print protection_form(), "\n";
    return 0;
  }
  if (@ARGV == 2 && $ARGV[0] eq '--namespaced') {
    load_module('namespace');
    load_module('limit');
    install_signal_handlers();
    prctl_or_die($PR_SET_CHILD_SUBREAPER, 1);
    my @run = enter_namespaced_run($ARGV[1]);
    $signal_scope_on = 0;    # The namespace is this run's protection.
    $base = resolve_base();
    return run_prepared(@run);
  }
  if (@ARGV && $ARGV[0] eq '--claim-tree') {
    fail(2, 'usage: remote-exec --claim-tree <caller host> <tree path> <base64 local root>') unless @ARGV == 4;
    shift @ARGV;
    install_signal_handlers();
    $base = resolve_base();
    claim_build_tree(@ARGV);
    return 0;
  }
  # --run-tree starts this program again inside the run's memory scope, as --run-tree-scoped with the pid of the parent
  # it started under, ahead of the same two arguments.
  my $scoped = @ARGV == 4 && $ARGV[0] eq '--run-tree-scoped';
  fail(2, 'usage: remote-exec --run-tree <tree path> <base64 command payload>')
    unless $scoped || (@ARGV == 3 && $ARGV[0] eq '--run-tree');
  load_module('limit');
  shift @ARGV;
  if (!$scoped) {
    my $parent = getppid();
    # The setting survives the exec calls: a parent that dies before the handlers are in place ends this process.
    prctl_or_die($PR_SET_PDEATHSIG, $SIGTERM_NUMBER);
    exec_in_memory_scope($^X, abs_path($0), '--run-tree-scoped', $parent, @ARGV);
  }
  my $parent_pid = shift @ARGV;
  my $requested_tree = shift @ARGV;
  my $payload = shift @ARGV;
  install_signal_handlers();
  prctl_or_die($PR_SET_CHILD_SUBREAPER, 1);
  prctl_or_die($PR_SET_PDEATHSIG, $SIGTERM_NUMBER);
  # The parent died between the fork and the prctl call: take the signal now.
  $shutdown_signal = $SIGTERM_NUMBER if getppid() != $parent_pid;
  $base = resolve_base();
  my ($tree, $relative_dir, $python_version, $argv) = decode_payload($payload);
  $requested_tree =~ s{\A~}{$ENV{HOME}};
  fail(2, "visible tree path does not match the command payload: $requested_tree != $tree")
    unless $requested_tree eq $tree;
  my ($name) = tree_request('driver', $requested_tree);
  enter_memory_limit();
  my $activity_lock = lock_tree_activity($name, 1);
  write_last_use($name, now_seconds());
  my $status = run_command_in_tree($tree, $relative_dir, $python_version, $argv);
  write_last_use($name, now_seconds());
  return $status;
}

# Runs the command in its tree and returns its exit status. The caller holds the tree's activity lock for the run.
sub run_command_in_tree {
  my ($tree, $relative_dir, $python_version, $argv) = @_;
  my $cwd = $relative_dir eq '.' ? $tree : "$tree/$relative_dir";
  fail(2, "command directory does not exist: $cwd") unless -d $cwd;
  my $namespaced = protection_form() eq 'pid-namespace';
  return 128 + $SIGTERM_NUMBER if caller_output_channel_closed();

  remove_stale_temp_dirs();
  my $temp_dir = create_temp_dir();
  my @run = ($tree, $cwd, $python_version, $argv, $temp_dir);
  return $namespaced ? run_in_namespace(@run) : run_prepared(@run);
}

# Prepares the command's world, runs the command, stops what it left and returns the run's exit status.
sub run_prepared {
  my ($tree, $cwd, $python_version, $argv, $temp_dir) = @_;
  my $env = build_environment($python_version, $temp_dir);

  for my $step (sub { install_node_modules($env, $tree) }, sub { install_toolchain($env, $tree, $cwd) }) {
    $step->();
    my $early = early_exit_status();
    next unless defined $early;
    $descendant_stop_failed ||= stop_descendants();
    rmtree $temp_dir;
    return $early;
  }

  my $cargo = "$base/cargo/bin/cargo";
  fail(127, "cargo is missing: $cargo; run setup") if $argv->[0] eq 'cargo' && !-f $cargo;
  my $slot_handle;
  my $slot_started_at = time();
  my ($slot_wait_seconds, $slot_acquired_at) = (0, 0);
  if (cargo_capable($argv)) {
    my $sccache = "$base/bin/sccache";
    fail(127, "sccache is missing: $sccache; run setup") unless -x $sccache;
    $env->{RUSTC_WRAPPER} = $sccache;
    $env->{SCCACHE_DIR} = "$base/cache/sccache";
    $env->{SCCACHE_CACHE_SIZE} = $SCCACHE_CACHE_SIZE;
    # One server per run: a server compiles under the TMPDIR it started with and dies with its run, so a shared one
    # fails other runs' builds. The idle timeout stays at sccache's default, which ends a server whose runner was killed.
    $env->{SCCACHE_SERVER_UDS} = "$temp_dir/sccache";
    $env->{CARGO_BUILD_JOBS} = $CARGO_BUILD_JOBS;
    ($slot_handle, $slot_wait_seconds, $slot_acquired_at) = acquire_slot(monotonic());
    if (!defined $slot_handle) {
      $descendant_stop_failed ||= stop_descendants();
      rmtree $temp_dir;
      return $descendant_stop_failed ? 2 : 128 + ($shutdown_signal // $SIGTERM_NUMBER);
    }
  }

  my @command = @$argv;
  $command[0] = $cargo if $argv->[0] eq 'cargo';
  if ($python_version ne '' && $argv->[0] eq 'uv' && cargo_capable($argv)) {
    @command = (@$argv[0, 1], '--python', $python_version, @$argv[2 .. $#$argv]);
  }
  fail(127, 'required remote tool nice is missing') unless which($env->{PATH}, 'nice');
  # The runner sets REMOTE_RUN_NICE to 19 on every build; 19 is also the default when it is unset.
  my $nice = $ENV{REMOTE_RUN_NICE} // '19';
  fail(2, "REMOTE_RUN_NICE must be an integer from 0 to 19: $nice") unless $nice =~ /\A(?:[0-9]|1[0-9])\z/;
  @command = ('nice', '-n', $nice, @command);
  my $status;
  if (defined $shutdown_signal) {
    $descendant_stop_failed ||= stop_descendants();
    if (defined $slot_handle) {
      release_slot($slot_handle, $slot_started_at, $slot_wait_seconds, $slot_acquired_at, $argv);
    }
    rmtree $temp_dir;
    return $descendant_stop_failed ? 2 : 128 + $shutdown_signal;
  }

  my $command_pid = fork();
  fail(2, "cannot fork the command: $!") unless defined $command_pid;
  if ($command_pid == 0) {
    chdir $cwd or fail(127, "cannot enter the command directory $cwd: $!");
    %ENV = %$env;
    join_memory_limit();
    raise_oom_score('the command');
    apply_signal_scope();
    exec @command or fail(127, "cannot start the command: $!");
  }

  while (!defined $status && !defined $shutdown_signal) {
    if (caller_output_channel_closed()) {
      $shutdown_signal = $SIGTERM_NUMBER;
      last;
    }
    reap_adopted_children($command_pid);
    if (waitpid($command_pid, WNOHANG) == $command_pid) {
      $status = $?;
      last;
    }
    select undef, undef, undef, 0.1;
  }
  if (defined $status) {
    # The run's sccache server, whose command line is its path alone, is expected to be left.
    my @remaining = grep { command_line($_) !~ m{/sccache\z} } @{descendant_pids($$)};
    print STDERR "remote-exec: command left child processes; stopping process ids @remaining\n"
      if @remaining;
  }

  # Every exit after the start stops what the command left running, adopted orphans included.
  $descendant_stop_failed ||= stop_descendants();
  check_memory_limit();
  if (defined $slot_handle) {
    release_slot($slot_handle, $slot_started_at, $slot_wait_seconds, $slot_acquired_at, $argv);
  }
  rmtree $temp_dir;
  # A process the command left behind outlived its stop wait: the tree stays held, so the runner reports 2 in place of
  # the command's own code.
  return 2 if $descendant_stop_failed;
  return $MEMORY_LIMIT_STATUS if $memory_limit_hit;
  return 128 + $shutdown_signal if !defined $status;
  return $status & 127 ? 128 + ($status & 127) : $status >> 8;
}

exit main();
