# The PID-namespace form of remote-exec.pl's signal protection, for a kernel below Landlock ABI 6. remote-exec.pl loads
# this file into its package.
#
# The outer remote-exec.pl stays on the host: it holds the tree's activity lock and the temp directory's name. It runs
# the rest of the run (preparation, command, leftover stop) in a second remote-exec.pl that is PID 1 of a new PID and
# mount namespace with its own /proc, so that code sees and signals only what the run started, and the kernel ends every
# process of the namespace when PID 1 exits. sudo creates the namespace and setpriv drops back to the caller before perl
# starts. The command line that runs as root holds only the runner's own words, numeric ids and limits. The command, its
# directory and its environment travel in a state file that only the caller opens.
#
# The state file is also the stop channel: the outer process holds its exclusive lock, and the inner one treats a lock
# it can take as a stop request. The kernel releases the lock when the outer process dies, however it dies. sudo keeps
# no file descriptor above stderr, so a pipe cannot carry this.

use strict;
use warnings;

use Fcntl qw(:flock O_WRONLY O_CREAT O_EXCL);
use IO::Handle;

our $base;
our $outer_lock;
our $shutdown_signal;

# The prlimit option of each row of /proc/<pid>/limits.
my %LIMIT_OPTION = (
  'cpu time' => 'cpu', 'file size' => 'fsize', 'data size' => 'data', 'stack size' => 'stack',
  'core file size' => 'core', 'resident set' => 'rss', 'processes' => 'nproc', 'open files' => 'nofile',
  'locked memory' => 'memlock', 'address space' => 'as', 'file locks' => 'locks', 'pending signals' => 'sigpending',
  'msgqueue size' => 'msgqueue', 'nice priority' => 'nice', 'realtime priority' => 'rtprio',
  'realtime timeout' => 'rttime');

# prlimit options that give the caller's resource limits back: the PAM session of sudo replaces them with root's.
sub caller_limits {
  open my $file, '<', '/proc/self/limits' or fail(2, "cannot read /proc/self/limits: $!");
  my @options;
  while (my $line = <$file>) {
    my ($name, $soft, $hard) = $line =~ /\AMax (.+?)\s{2,}(\S+)\s+(\S+)/ or next;
    push @options, "--$LIMIT_OPTION{$name}=$soft:$hard" if $LIMIT_OPTION{$name};
  }
  return @options;
}

# The words up to the program that runs inside the namespace as the caller.
sub namespace_prefix {
  my ($gid, @groups) = split ' ', $(;
  my %seen;
  @groups = grep { !$seen{$_}++ } @groups;
  return ('sudo', '-n', '--', 'prlimit', caller_limits(), '--', 'unshare', '--pid', '--mount', '--fork', '--kill-child', '--mount-proc', '--',
    'setpriv', "--reuid=$<", "--regid=$gid", @groups ? '--groups=' . join(',', @groups) : '--clear-groups',
    '--inh-caps=-all', '--no-new-privs', '--');
}

# Undef when this account can create the namespace, else why not. It runs the whole chain around `true`.
sub namespace_refusal {
  pipe(my $reader, my $writer) or fail(2, "cannot pipe for the namespace check: $!");
  my $pid = fork();
  fail(2, "cannot fork the namespace check: $!") unless defined $pid;
  if ($pid == 0) {
    close $reader;
    open(STDIN, '<', '/dev/null') && open(STDOUT, '>&', $writer) && open(STDERR, '>&', $writer) or exit 127;
    exec(namespace_prefix(), 'true') or print "cannot start sudo: $!\n";
    exit 127;
  }
  close $writer;
  my @lines = <$reader>;
  close $reader;
  waitpid($pid, 0) == $pid or fail(2, "cannot wait for the namespace check: $!");
  return undef if $? == 0;
  chomp @lines;
  return @lines ? join('; ', @lines) : "the namespace check ended with status $?";
}

# Runs the prepared run inside a new namespace and returns its exit status.
sub run_in_namespace {
  my ($tree, $cwd, $python_version, $argv, $temp_dir) = @_;
  my $path = "$temp_dir/namespace-run";
  sysopen my $state, $path, O_WRONLY | O_CREAT | O_EXCL, 0600 or fail(2, "cannot create $path: $!");
  flock $state, LOCK_EX or fail(2, "cannot lock $path: $!");
  my @fields = (umask(), $tree, $cwd, $python_version, $temp_dir, scalar(keys %ENV),
    (map { "$_=$ENV{$_}" } keys %ENV), @$argv);
  print {$state} map({"$_\0"} @fields) and $state->flush or fail(2, "cannot write $path: $!");

  my $pid = fork();
  fail(2, "cannot fork the namespace: $!") unless defined $pid;
  if ($pid == 0) {
    # Its own process group: a signal to the runner's group reaches the runner alone, which asks for the stop. A
    # signal to sudo would end unshare and, with it, every process of the run at once.
    setpgrp(0, 0) or fail(2, "cannot leave the runner's process group: $!");
    join_memory_limit();    # Every process of the namespace starts under the limit.
    exec(namespace_prefix(), $^X, abs_path($0), '--namespaced', $path) or fail(127, "cannot start sudo: $!");
  }
  my $stop_requested;
  while (waitpid($pid, WNOHANG) != $pid) {
    if (!$stop_requested && (defined $shutdown_signal || caller_output_channel_closed())) {
      flock $state, LOCK_UN or fail(2, "cannot unlock $path: $!");
      $stop_requested = 1;
    }
    select undef, undef, undef, 0.1;
  }
  my $status = $?;
  my $limit_status = memory_limit_status();
  rmtree $temp_dir;    # The inner run removes it; this covers a namespace that ended before it could.
  return $limit_status if defined $limit_status;
  my $code = $status & 127 ? 128 + ($status & 127) : $status >> 8;
  # The inner run stops as for SIGTERM; report the signal that the runner itself received.
  return 128 + $shutdown_signal if defined $shutdown_signal && $code == 128 + 15;
  return $code;
}

# Reads and removes the state file, takes on the outer process's environment and umask, and returns what to run.
sub enter_namespaced_run {
  my ($path) = @_;
  open my $state, '<', $path or fail(2, "cannot read $path: $!");
  my $raw = do { local $/; <$state> };
  unlink $path or fail(2, "cannot remove $path: $!");
  my @fields = split /\0/, $raw, -1;
  pop @fields;
  my ($mask, $tree, $cwd, $python_version, $temp_dir, $variables) = splice @fields, 0, 6;
  %ENV = map { split /=/, $_, 2 } splice @fields, 0, $variables;
  umask $mask;
  $outer_lock = $state;
  return ($tree, $cwd, $python_version, \@fields, $temp_dir);
}

1;
