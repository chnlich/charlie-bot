# The memory limit of one command run, loaded by remote-exec.pl, which supplies fail().
#
# The runner starts itself again inside a transient, delegated scope of the account's user service manager, then splits
# the scope into two cgroups: "runner" holds the runner alone, and "command" holds every process the runner starts for
# the command (the preparation steps, the command, its sccache server and everything those start). The command cgroup
# has the limit, so the memory of those processes and of the tmpfs files they write (TMPDIR is on /dev/shm) counts
# toward it, and swap does not extend it. At the limit the kernel ends every process of the command cgroup at once
# (memory.oom.group); the runner stays outside, so it still removes TMPDIR and reports. A process that the command
# starts through the user service manager (systemd-run, a user unit) gets its own cgroup, outside the limit. systemd
# removes the scope, both cgroups with it, when the runner exits.
#
# In the PID-namespace form (remote-exec.namespace.pl) the process that creates the namespace joins the command cgroup,
# so the whole namespace, its inner runner included, is under the limit. Only the outer runner writes cgroup files,
# watches the limit and reports.

use strict;
use warnings;

my $MEMORY_LIMIT_BYTES = 20 * 1024**3;

# OOMPolicy=continue: under the stop policy systemd would end the whole scope, the runner included, after a kill.
my @SCOPE = (
  'systemd-run', '--user', '--scope', '--quiet', '--collect',
  '--property=Delegate=yes', '--property=OOMPolicy=continue', '--',
);

my $command_cgroup;    # The command cgroup's directory, once enter_memory_limit() has made it.

sub limit_fail {
  my ($step) = @_;
  fail(2, "cannot set the memory limit, so the command did not start: $step");
}

# Replaces this process with @command inside a new scope. The pid stays the same. A first scope that runs `true` finds
# out whether the user service manager creates one, so that this program reports the failure itself.
sub exec_in_memory_scope {
  my (@command) = @_;
  my $pid = open(my $reader, '-|');
  limit_fail("cannot fork systemd-run: $!") unless defined $pid;
  if ($pid == 0) {
    open(STDERR, '>&', \*STDOUT) or exit 127;
    exec @SCOPE, 'true' or do { print "cannot start systemd-run: $!\n"; exit 127 };
  }
  my $output = do { local $/; <$reader> } // '';
  if (!close $reader) {
    my $detail = join ' ', split /\s*\n/, $output;
    limit_fail("systemd-run could not create a scope (status $?): $detail");
  }
  exec @SCOPE, @command or limit_fail("cannot start systemd-run: $!");
}

sub write_cgroup_file {
  my ($path, $value) = @_;
  my $file;
  open($file, '>', $path) && print({$file} "$value\n") && close($file)
    or limit_fail("cannot write $value to $path: $!");
}

# Called in the runner, inside its new scope. The runner leaves the scope's own cgroup first, because a cgroup with
# processes cannot give its children the memory controller.
sub enter_memory_limit {
  open my $file, '<', '/proc/self/cgroup' or limit_fail("cannot read /proc/self/cgroup: $!");
  my ($path) = map { m{\A0::(/.*\.scope)\n\z} ? $1 : () } <$file>;
  limit_fail('the runner is not in a scope of its own') unless defined $path;
  my $scope = "/sys/fs/cgroup$path";
  for my $name (qw(runner command)) {
    mkdir "$scope/$name" or limit_fail("cannot create the cgroup $scope/$name: $!");
  }
  write_cgroup_file("$scope/runner/cgroup.procs", $$);
  write_cgroup_file("$scope/cgroup.subtree_control", '+memory');
  write_cgroup_file("$scope/command/memory.max", $MEMORY_LIMIT_BYTES);
  write_cgroup_file("$scope/command/memory.swap.max", 0);
  write_cgroup_file("$scope/command/memory.oom.group", 1);
  $command_cgroup = "$scope/command";
}

# Moves the calling command child, and with it everything it starts, under the limit. The inner runner of a namespaced
# run is under it already and has no command cgroup of its own to join.
sub join_memory_limit {
  return unless defined $command_cgroup;
  write_cgroup_file("$command_cgroup/cgroup.procs", $$);
}

sub memory_event {
  my ($file_name, $event) = @_;
  my $path = "$command_cgroup/$file_name";
  open my $file, '<', $path or fail(2, "cannot read $path: $!");
  my ($count) = map { /\A\Q$event\E ([0-9]+)$/ ? $1 : () } <$file>;
  fail(2, "no $event count in $path") unless defined $count;
  return $count;
}

# Whether the kernel has ended a process of the run because the run reached its limit. The local "oom" count rises only
# for this cgroup's own limit, so a host that runs out of memory does not count. Says so on stderr when it has.
sub memory_limit_reached {
  return 0 unless defined $command_cgroup;    # The inner runner of a namespaced run: the outer one watches.
  return 0 unless memory_event('memory.events.local', 'oom') && memory_event('memory.events', 'oom_kill');
  my $gib = $MEMORY_LIMIT_BYTES / 1024**3;
  my $limit = $gib >= 1 ? "$gib GiB" : ($MEMORY_LIMIT_BYTES / 1024**2) . ' MiB';
  print STDERR "remote-exec: the run reached its memory limit of $limit, so the kernel ended its processes\n";
  return 1;
}

1;
