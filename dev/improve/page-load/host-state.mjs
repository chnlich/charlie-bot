// The host state that each navigation's matching-delta rows carry: the host's 1-minute load average, and whether a
// serve trial other than the side's own runs. Both reads are read-only: /proc/loadavg, and the process table from ps.
// Nothing is signalled or killed.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';

// The serve trial's command as scripts/release/trial.sh --serve runs it.
const SERVE_TRIAL = 'trial.sh --serve';

// The 1-minute load average: the first field of /proc/loadavg.
export function loadavgOneMinuteOf(text) {
  const match = /^(\d+(?:\.\d+)?)\s/.exec(text);
  if (match === null) throw new Error(`/proc/loadavg has no 1-minute load average: ${JSON.stringify(text)}`);
  return Number(match[1]);
}

// The process table from `ps -eo pid=,ppid=,sid=,args=`: one { pid, ppid, sid, args } for each line.
export function processesOf(psText) {
  return psText.split('\n').filter((line) => line.trim() !== '').map((line) => {
    const match = /^\s*(\d+)\s+(\d+)\s+(\d+|-1)\s+(.*)$/.exec(line);
    if (match === null) throw new Error(`a ps line has no pid, ppid, sid and args: ${JSON.stringify(line)}`);
    return { pid: Number(match[1]), ppid: Number(match[2]), sid: Number(match[3]), args: match[4] };
  });
}

// Whether a serve trial runs other than the run's own. The run's own trial is every process in the session of `pid`:
// dev/improve/trial-side.sh heads a side's session with its job, so each process of a side, its trial included, has
// that session id. The parents of `pid` are the own trial's as well. A process whose args name the serve trial and that
// is neither is another trial.
export function otherTrialServeRunning(processes, pid) {
  const self = processes.find((entry) => entry.pid === pid);
  if (self === undefined) throw new Error(`the process table has no line for the run's pid ${pid}`);
  const parentOf = new Map(processes.map((entry) => [entry.pid, entry.ppid]));
  const ancestors = new Set();
  for (let at = parentOf.get(pid); at !== undefined && !ancestors.has(at); at = parentOf.get(at)) {
    ancestors.add(at);
  }
  return processes.some((entry) => (
    entry.args.includes(SERVE_TRIAL) && entry.sid !== self.sid && !ancestors.has(entry.pid)
  ));
}

// The host state from the /proc/loadavg text and the ps text, as seen by the process `pid`.
export function hostStateOf({ loadavg, psText, pid }) {
  return {
    loadavg_1m: loadavgOneMinuteOf(loadavg),
    other_trial_serve_running: otherTrialServeRunning(processesOf(psText), pid),
  };
}

// The host state now, read from /proc/loadavg and from ps.
export function readHostState() {
  return hostStateOf({
    loadavg: fs.readFileSync('/proc/loadavg', 'utf8'),
    // The whole process table must fit: Node's default 1 MiB maxBuffer makes ps fail with ENOBUFS on a busy host.
    psText: execFileSync('ps', ['-eo', 'pid=,ppid=,sid=,args='], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 }),
    pid: process.pid,
  });
}
