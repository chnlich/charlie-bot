import { spawnSync } from 'node:child_process';

import { endedReason, listedRules, ownerComment, ownerOfComment, readOwnerStat } from './syn-rules.mjs';

const HANDLED_SIGNALS = ['SIGINT', 'SIGTERM', 'SIGHUP'];
const LOOPBACK_DST = '127.0.0.1/32';

// The signal handlers this module has installed and not yet removed, in every dropper of this process.
const armedHandlers = new Set();

// Runs `sudo -n iptables -w <args>`. A failure to start sudo throws.
function runSudoIptables(args) {
  const result = spawnSync('sudo', ['-n', 'iptables', '-w', ...args], { encoding: 'utf8' });
  if (result.error) {
    throw result.error;
  }
  return { status: result.status, stdout: result.stdout, stderr: result.stderr };
}

// Runs one iptables call. A status other than 0 or `okStatus` throws.
function iptables(runIptables, args, okStatus = 0) {
  const result = runIptables(args);
  if (result.status !== 0 && result.status !== okStatus) {
    throw new Error(`sudo iptables ${args.join(' ')} exited ${result.status}: ${result.stderr.trim()}`);
  }
  return result;
}

// Drops only new TCP SYNs from this host to the bench's loopback proxy. Linux then retries each connection attempt
// with its normal TCP timer, and a retransmission after the blackout reaches the proxy.
//
// Each rule's comment names this process by pid and start time (syn-rules.mjs). The rule is removed by restore(), by
// the exit event, or by SIGINT, SIGTERM or SIGHUP when nothing else handles the signal. Each drop() first removes the
// rules whose owner has ended, so a rule left by a killed run goes at the next drop().
export class LoopbackSynDropper {
  #port;
  #spec = null;
  #signalHandlers = new Map();
  #runIptables;
  #readOwner;
  #log;
  #onExit = () => this.#removeRule('exit');

  constructor(port, {
    runIptables = runSudoIptables,
    readOwner = readOwnerStat,
    log = (line) => process.stderr.write(`${line}\n`),
  } = {}) {
    this.#port = port;
    this.#runIptables = runIptables;
    this.#readOwner = readOwner;
    this.#log = log;
  }

  // The SYN match for the port. The insert and the delete share it.
  #match() {
    return [
      '-p', 'tcp',
      '-d', LOOPBACK_DST,
      '--dport', String(this.#port),
      '--tcp-flags', 'SYN,RST,ACK', 'SYN',
    ];
  }

  // Whether a listed rule drops TCP to this port, with or without a comment. `-C` cannot answer this: it matches a spec
  // token for token, so a tagged rule does not match the spec without its comment.
  #dropsPort(rule) {
    return rule.proto === 'tcp' && rule.port === String(this.#port) && rule.dst === LOOPBACK_DST
      && rule.target === 'DROP';
  }

  drop() {
    if (this.#spec !== null) {
      throw new Error(`the loopback SYN drop for port ${this.#port} is already active`);
    }
    const remaining = this.#removeEndedOwners();
    if (remaining.some((rule) => this.#dropsPort(rule))) {
      throw new Error(`the loopback SYN drop rule for port ${this.#port} already exists`);
    }
    const match = this.#match();
    const spec = [...match, '-m', 'comment', '--comment', ownerComment(this.#owner()), '-j', 'DROP'];
    iptables(this.#runIptables, ['-I', 'OUTPUT', '1', ...spec]);
    this.#spec = spec;
    this.#arm();
  }

  // A failed delete leaves the drop active, so the handlers stay armed and a later restore(), the exit event or a
  // signal can delete the rule again. The delete's error reaches the caller.
  restore() {
    if (this.#spec === null) {
      throw new Error(`the loopback SYN drop for port ${this.#port} is not active`);
    }
    iptables(this.#runIptables, ['-D', 'OUTPUT', ...this.#spec]);
    this.#spec = null;
    this.#disarm();
  }

  #owner() {
    const { startTime } = this.#readOwner(process.pid);
    return { pid: process.pid, startTime };
  }

  // Deletes each rule whose owner has ended, logs one line per deletion, and returns the rules that remain. A rule that
  // another process deleted first is not logged.
  #removeEndedOwners() {
    const listing = iptables(this.#runIptables, ['-S', 'OUTPUT']).stdout;
    const remaining = [];
    for (const rule of listedRules(listing)) {
      const owner = rule.comment === null ? null : ownerOfComment(rule.comment);
      const reason = owner === null ? null : endedReason(owner, this.#readOwner(owner.pid));
      if (reason === null) {
        remaining.push(rule);
        continue;
      }
      if (iptables(this.#runIptables, ['-D', 'OUTPUT', ...rule.spec], 1).status === 0) {
        this.#log(`loopback SYN drop: removed the rule for port ${rule.port}, owner pid ${owner.pid} `
          + `(start ${owner.startTime}): ${reason}`);
      }
    }
    return remaining;
  }

  #arm() {
    process.on('exit', this.#onExit);
    for (const signal of HANDLED_SIGNALS) {
      const handler = () => this.#onSignal(signal);
      this.#signalHandlers.set(signal, handler);
      armedHandlers.add(handler);
      process.on(signal, handler);
    }
  }

  #disarm() {
    process.off('exit', this.#onExit);
    for (const [signal, handler] of this.#signalHandlers) {
      process.off(signal, handler);
      armedHandlers.delete(handler);
    }
    this.#signalHandlers.clear();
  }

  // A listener this module did not install handles the signal, so the signal is left to it, and the exit event still
  // removes the rule. Otherwise the rule goes, the handlers go, and the signal ends the process as it would without
  // this drop. A failed removal is logged; the rule then waits for the next sweep.
  #onSignal(signal) {
    if (process.listeners(signal).some((listener) => !armedHandlers.has(listener))) {
      return;
    }
    this.#removeRule(signal);
    this.#disarm();
    if (process.listenerCount(signal) === 0) {
      process.kill(process.pid, signal);
    }
  }

  // Removes the rule on an exit or a signal. A failure is logged; the next drop() removes the rule once its owner
  // has ended.
  #removeRule(cause) {
    try {
      this.restore();
    } catch (error) {
      this.#log(`loopback SYN drop: removing the rule for port ${this.#port} on ${cause} failed: ${error.message}`);
    }
  }
}
