// The loopback SYN-drop rules the dropper owns: the comment that names each rule's owner process, the owner's state
// in /proc, and the parse of `iptables -S OUTPUT`.

import fs from 'node:fs';

const OWNER_PREFIX = 'charliebot-syn-drop';
const OWNER_COMMENT = /^charliebot-syn-drop:pid=(\d+):start=(\d+)$/;

// The comment that names an owner: its pid and its start time (field 22 of /proc/<pid>/stat).
export function ownerComment({ pid, startTime }) {
  return `${OWNER_PREFIX}:pid=${pid}:start=${startTime}`;
}

// The owner a rule comment names, or null for a comment without the prefix. A prefixed comment that does not parse
// is an error.
export function ownerOfComment(comment) {
  if (!comment.startsWith(OWNER_PREFIX)) {
    return null;
  }
  const match = OWNER_COMMENT.exec(comment);
  if (match === null) {
    throw new Error(`the loopback SYN drop comment "${comment}" does not name an owner`);
  }
  return { pid: match[1], startTime: match[2] };
}

// The state and start time of the process with `pid`, or null when no process has that pid.
export function readOwnerStat(pid) {
  let text;
  try {
    text = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
  } catch (error) {
    if (error.code === 'ENOENT' || error.code === 'ESRCH') {
      return null;
    }
    throw error;
  }
  // The command name sits in parentheses and may hold spaces, so the fields are read after the last ')'.
  // Field 3 (state) is the first of them, so field 22 (start time) is the twentieth.
  const fields = text.slice(text.lastIndexOf(')') + 2).split(' ');
  return { state: fields[0], startTime: fields[19] };
}

// Why an owner no longer holds its rule: no process has its pid, its process is a zombie or dead, or its pid now
// runs another process. Null while the owner is alive.
export function endedReason(owner, stat) {
  if (stat === null || stat.state === 'Z' || stat.state === 'X') {
    return 'owner exited';
  }
  if (stat.startTime !== owner.startTime) {
    return 'owner pid reused';
  }
  return null;
}

// The OUTPUT rules that `iptables -S OUTPUT` lists. Each has its spec (the arguments `-D` takes, with quotes removed),
// its protocol (-p), its destination (-d), its --dport, its target (-j) and its --comment; a field the rule does not
// have is null.
export function listedRules(listing) {
  return listing.split('\n')
    .filter((line) => line.startsWith('-A OUTPUT '))
    .map((line) => {
      const spec = [...line.slice('-A OUTPUT '.length).matchAll(/"([^"]*)"|(\S+)/g)].map((m) => m[1] ?? m[2]);
      return {
        spec,
        proto: valueAfter(spec, '-p'),
        dst: valueAfter(spec, '-d'),
        port: valueAfter(spec, '--dport'),
        target: valueAfter(spec, '-j'),
        comment: valueAfter(spec, '--comment'),
      };
    });
}

function valueAfter(tokens, flag) {
  const index = tokens.indexOf(flag);
  return index < 0 ? null : tokens[index + 1];
}
