# Makes room on this build host: removes the build directories (see @ROOM_TARGETS) of the trees that the same caller host
# owns. First those of the finished trees that stdin names, one per line, whatever the free space; then those of the least
# recently used trees, until the free space reaches the floor plus the growth of the builds that may run.
#
# remote-exec.pl loads this file after its own helpers are defined, so the functions here call its tree, owner and lock
# helpers. Each removal is decided under the owner lock, just before it runs, by the same checks as a sweep: the owner
# record is current and names the caller, the tree is not the build's own, its last use is older than
# ROOM_RECENT_SECONDS, its activity lock is free, no process uses the tree, and the directory is a build directory that
# room_is_build_dir admits. A removal also holds the host's bench lock, so no timed bench step runs beside it.
#
# Modes: delete removes; dry-run prints what delete would remove and removes nothing. Delete writes an enough or short
# row to the log, and dry-run writes none.
#
# A delete-mode request that names its own tree holds a lock keyed by that tree's name for its whole pass, so two
# requests for one tree never clean at once on this host. A request that waited for the lock reads the free space only
# after the holder's pass ended, so it decides from a fresh reading, never from one taken before its wait.

use strict;
use warnings;

use Fcntl qw(:flock O_RDWR O_WRONLY O_CREAT O_APPEND);
use File::Path qw(remove_tree);
use POSIX qw(strftime);

my $ROOM_RECENT_SECONDS = 600;
# The KiB that one running build may add to the disk. Over the 9,657 room checks that the second build host logged from
# 2026-12-15 to 2026-12-25 with builds running, the free space fell by at most 28 GiB per running build in 90% of them
# and 40 GiB in 95%; with all four slots held it fell by 82 GiB at 90% and 108 GiB at 95%. The reserve covers every
# slot, because builds that start together each check before any of them holds one.
my $ROOM_BUILD_GROWTH_KIB = 30 * 1048576;
# The longest that one request waits for a bench to release the bench lock.
my $ROOM_BENCH_WAIT_SECONDS = 120;
# The build slots of a host, set by remote-exec.pl.
our $SLOT_COUNT;
# The build directories a removal may take, each relative to its tree: rust/target and web/target, and target, the
# build directory of a cargo workspace at the tree's root. %ROOM_TARGET_MARKER names the file that a directory must hold
# to be removed. Cargo writes CACHEDIR.TAG into the target directory it creates, and a repository may keep its sources
# in a directory named target, so the root target needs the marker.
my @ROOM_TARGETS = ('rust/target', 'web/target', 'target');
my %ROOM_TARGET_MARKER = ('target' => 'CACHEDIR.TAG');
my %ROOM_MODES = map { $_ => 1 } ('delete', 'dry-run');

# The free KiB of the file system that holds $path, from df.
sub room_free_kib {
  my ($path) = @_;
  open my $df, '-|', 'df', '-Pk', '--', $path or fail(2, "cannot run df for $path: $!");
  my @lines = <$df>;
  close $df or fail(2, "df failed for $path: status " . ($? >> 8));
  my @fields = split ' ', ($lines[1] // '');
  fail(2, "cannot read the free space of $path from df") unless @fields >= 4 && $fields[3] =~ /\A[0-9]+\z/;
  return $fields[3];
}

# Appends one row to the build directory log: UTC time, event, path, size in MiB or -, free MiB after the event.
sub room_log_row {
  my ($base_dir, $event, $path, $size_bytes, $free_kib) = @_;
  my $log = "$base_dir/build-dirs.log";
  sysopen my $file, $log, O_WRONLY | O_CREAT | O_APPEND, 0600 or fail(2, "cannot open build directory log $log: $!");
  flock $file, LOCK_EX or fail(2, "cannot lock build directory log $log: $!");
  my $size = defined $size_bytes ? int($size_bytes / 1048576) : '-';
  my $time = strftime('%Y-%m-%dT%H:%M:%SZ', gmtime);
  print {$file} join("\t", $time, $event, $path, $size, int($free_kib / 1024)), "\n"
    or fail(2, "cannot write build directory log $log: $!");
  close $file or fail(2, "cannot close build directory log $log: $!");
}

# Removes one build directory, and fails when any part of it stays.
sub room_remove_dir {
  my ($path) = @_;
  my $errors = [];
  remove_tree($path, { error => \$errors });
  if (@$errors || -e $path) {
    my @details = map { my ($part, $message) = %$_; "$part: $message" } @$errors;
    push @details, "$path still exists" if -e $path;
    fail(2, "cannot remove build directory $path: " . join('; ', @details));
  }
}

# True when $tree/$target is a build directory that a removal may take: a directory that is not a symlink and, when
# %ROOM_TARGET_MARKER names a marker for $target, a directory that holds that marker as a regular file, not a symlink.
sub room_is_build_dir {
  my ($tree, $target) = @_;
  return 0 if -l $tree;
  my $path = $tree;
  for my $component (split m{/}, $target) {
    $path .= "/$component";
    return 0 if -l $path;
  }
  return 0 unless -d $path;
  my $marker = $ROOM_TARGET_MARKER{$target};
  return 1 unless defined $marker;
  my $marker_path = "$path/$marker";
  return -f $marker_path && !-l $marker_path ? 1 : 0;
}

# The host's bench lock, taken for one removal of a build directory or a tree: the file that dev/poor-network/lock.sh names, under this account's home
# from its passwd entry, or BENCH_LOCK_FILE. Waits until $deadline (epoch seconds) and returns undef when a bench still
# holds it then.
sub lock_bench {
  my ($deadline) = @_;
  my $path = $ENV{BENCH_LOCK_FILE} || (getpwuid($<))[7] . '/pn-runs/.bench.lock';
  my $dir = $path =~ s{/[^/]*\z}{}r;
  mkdir $dir or -d $dir or fail(2, "cannot create the bench lock directory $dir: $!");
  sysopen my $handle, $path, O_RDWR | O_CREAT, 0666 or fail(2, "cannot open the bench lock $path: $!");
  until (flock $handle, LOCK_EX | LOCK_NB) {
    return undef if time() >= $deadline;
    select undef, undef, undef, 0.2;
  }
  return $handle;
}

# The lock that a cleaner holds beside the bench lock for one removal, so that another cleaner can tell its removal from
# a bench step. $mode is LOCK_EX for a removal, which then holds the returned handle, or LOCK_SH for the question, which
# gets undef when a removal holds it.
sub room_removal_lock {
  my ($base_dir, $mode) = @_;
  my $path = "$base_dir/cleaner-removal.lock";
  sysopen my $handle, $path, O_RDWR | O_CREAT, 0600 or fail(2, "cannot open the removal lock $path: $!");
  return $handle if flock $handle, $mode | ($mode == LOCK_SH ? LOCK_NB : 0);
  return undef;
}

# The current owner records of the caller host, each with its tree's name and last use, least recently used first, as an
# array reference, the trees that %$finished names before the others. A tree without a last-use record is left out, and make_room skips a tree without a build directory.
# The records are read under the owner lock, so a claim's write is never seen half done. The result is undef when the
# lock stayed held to $deadline (epoch seconds, or undef for no bound).
sub room_candidates {
  my ($base_dir, $caller_host, $own_name, $finished, $deadline) = @_;
  my $owners = "$base_dir/tree-owners";
  return [] unless -d $owners;
  my $lock = lock_tree_owners($deadline);
  return undef unless defined $lock;
  opendir my $dir, $owners or fail(2, "cannot read build host owner records $owners: $!");
  my @names = grep { !/\A\.\.?\z/ } readdir $dir;
  closedir $dir;
  my @candidates;
  for my $owner (sort @names) {
    next if defined $own_name && $owner eq $own_name;
    my ($recorded_host, undef, $format) = read_owner_record("$owners/$owner");
    next unless $format eq 'current' && $recorded_host eq $caller_host;
    my $last_use = read_last_use($owner);
    next unless defined $last_use;
    push @candidates, { name => $owner, last_use => $last_use, finished => $finished->{$owner} ? 1 : 0 };
  }
  return [sort { $b->{finished} <=> $a->{finished} || $a->{last_use} <=> $b->{last_use} || $a->{name} cmp $b->{name} }
    @candidates];
}

# The lock that serializes the cleaning passes of delete-mode requests for one own tree on this host. Its file is
# keyed by the tree's name and stays once created, so a request that finds it locked waits on the same inode; the
# kernel releases the lock when the holder exits or is killed.
sub lock_make_room {
  my ($base_dir, $own_name) = @_;
  fail(2, "invalid own tree name: $own_name") unless $own_name =~ /\A[A-Za-z0-9._-]+\z/;
  my $lock_dir = "$base_dir/make-room-locks";
  if (!-d $lock_dir) {
    mkdir $lock_dir, 0700 or -d $lock_dir or fail(2, "cannot create make-room lock directory $lock_dir: $!");
  }
  my $path = "$lock_dir/$own_name.lock";
  sysopen my $handle, $path, O_RDWR | O_CREAT, 0600 or fail(2, "cannot open make-room lock $path: $!");
  flock $handle, LOCK_EX or fail(2, "cannot lock the make-room pass of $own_name: $!");
  return $handle;
}

# Makes room on this host. Prints each dry-run removal on stdout and each removal on stderr, then one summary line on
# stdout: make-room: <enough|short> free_kib=N removed=N in_use=N recent=N cut=<0|1> lock=<0|1> reserve_kib=N bench=<0|1> freed_kib=N.
# The level to reach is the floor plus reserve_kib, the growth of the builds that may run. Floor 0 is always enough and
# reserves nothing. bench is 1 when a bench held the bench lock past the wait, which ends the removals. The budget is in seconds from the call. The first removal is always made, so a sweep whose
# trees used up their share still makes room; once the budget ends after that removal, no further build directory is
# taken, and cut is 1. The owner_wait argument is budget or unbounded: budget ends each wait for the tree owner lock at
# the budget's deadline, and lock is 1 when the lock stayed held to it, which also makes cut 1. unbounded waits for the
# lock as long as it takes.
sub make_room {
  my ($base_dir, $caller_host, $floor_kib, $own_arg, $mode, $budget_seconds, $owner_wait) = @_;
  fail(2, "invalid caller host: $caller_host") unless $caller_host =~ /\A[A-Za-z0-9._-]+\z/;
  fail(2, 'the free-space floor must be a whole number of KiB: ' . $floor_kib) unless $floor_kib =~ /\A[0-9]+\z/;
  fail(2, "make-room mode must be delete or dry-run: $mode") unless $ROOM_MODES{$mode};
  fail(2, "the make-room budget must be a whole number of seconds: $budget_seconds")
    unless $budget_seconds =~ /\A[0-9]+\z/;
  fail(2, "the owner lock wait must be budget or unbounded: $owner_wait")
    unless $owner_wait =~ /\A(?:budget|unbounded)\z/;
  my $deadline = time() + $budget_seconds;
  my $owner_deadline = $owner_wait eq 'budget' ? $deadline : undef;
  my $cut = 0;
  my $lock_held = 0;
  my $bench_held = 0;
  my $bench_deadline = time() + $ROOM_BENCH_WAIT_SECONDS;
  $bench_deadline = $deadline if $deadline < $bench_deadline;
  my $reserve_kib = $floor_kib ? $SLOT_COUNT * $ROOM_BUILD_GROWTH_KIB : 0;
  my $level_kib = $floor_kib + $reserve_kib;
  my %finished = map { $_ => 1 } grep { length } map { my $line = $_; chomp $line; $line } <STDIN>;
  my $own_name = $own_arg eq '-' ? undef : $own_arg;
  # The room lock comes before the first free-space read: a same-tree request that waited for it reads the space only
  # once the holder's pass ended, so it never decides from a reading taken before its wait.
  my $room_lock = $mode eq 'delete' && defined $own_name ? lock_make_room($base_dir, $own_name) : undef;
  my $free = room_free_kib($base_dir);
  my %count = (removed => 0, in_use => 0, recent => 0, freed_kib => 0);
  my $found = room_candidates($base_dir, $caller_host, $own_name, \%finished, $owner_deadline);
  $lock_held = 1 unless defined $found;
  my @candidates = $lock_held ? () : @$found;
  for my $candidate (@candidates) {
    last if !$candidate->{finished} && $free >= $level_kib;
    if ($count{removed} && time() >= $deadline) {
      $cut = 1;
      last;
    }
    my ($bench_lock, $removal_lock);
    if ($mode eq 'delete') {
      $bench_lock = lock_bench($bench_deadline);
      # Another cleaner's removal is no bench: wait for it as long as for the owner lock.
      while (!$bench_lock && !room_removal_lock($base_dir, LOCK_SH)
        && (!defined $owner_deadline || time() < $owner_deadline)) {
        $bench_lock = lock_bench(time() + 1);
      }
      if (!$bench_lock) {
        if (room_removal_lock($base_dir, LOCK_SH)) {
          $bench_held = 1;
        } else {
          $cut = 1;
        }
        last;
      }
      $removal_lock = room_removal_lock($base_dir, LOCK_EX);
    }
    my $lock = lock_tree_owners($owner_deadline);
    if (!defined $lock) {
      $lock_held = 1;
      last;
    }
    my $name = $candidate->{name};
    my $owner_path = "$base_dir/tree-owners/$name";
    next unless -f $owner_path;
    my ($recorded_host, undef, $format) = read_owner_record($owner_path);
    next unless $format eq 'current' && $recorded_host eq $caller_host;
    my ($tree_name) = tree_request($caller_host, "$base_dir/trees/$name");
    my $tree = "$base_dir/trees/$tree_name";
    my @targets = grep { room_is_build_dir($tree, $_) } @ROOM_TARGETS;
    next unless @targets;
    my $last_use = read_last_use($name);
    next unless defined $last_use;
    if (now_seconds() - $last_use <= $ROOM_RECENT_SECONDS) {
      $count{recent}++;
      next;
    }
    my $activity_lock = lock_tree_activity($name, 0);
    if (!ref $activity_lock) {
      $count{in_use}++;
      next;
    }
    if (defined process_uses_tree($tree, { $$ => 1, getppid() => 1 })) {
      $count{in_use}++;
      next;
    }
    for my $target (@targets) {
      last if !$candidate->{finished} && $free >= $level_kib;
      if ($count{removed} && time() >= $deadline) {
        $cut = 1;
        last;
      }
      my $target_path = "$tree/$target";
      my (undef, $bytes) = tree_metrics($target_path);
      my $row = "$name/$target";
      if ($mode eq 'dry-run') {
        printf "would-delete %s %d MiB\n", $row, int($bytes / 1048576);
        $free += int($bytes / 1024);
      } else {
        room_remove_dir($target_path);
        $free = room_free_kib($base_dir);
        printf STDERR "deleted %s %d MiB\n", $row, int($bytes / 1048576);
        room_log_row($base_dir, 'delete', $row, $bytes, $free);
      }
      $count{removed}++;
      $count{freed_kib} += int($bytes / 1024);
    }
  }
  $cut = 1 if $lock_held;
  my $outcome = $free >= $level_kib ? 'enough' : 'short';
  room_log_row($base_dir, $outcome, $own_name // '-', undef, $free) unless $mode eq 'dry-run';
  print "make-room: $outcome free_kib=$free removed=$count{removed} in_use=$count{in_use} "
    . "recent=$count{recent} cut=$cut lock=$lock_held reserve_kib=$reserve_kib bench=$bench_held freed_kib=$count{freed_kib}\n";
}

1;
