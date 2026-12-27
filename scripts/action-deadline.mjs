// The deadline a caller gives a headless-Chrome check, as an absolute time in epoch milliseconds: the check ends
// itself by then with its own reason, however late it started. A caller that also bounds the process with `timeout`
// sets the deadline a little before that bound, so the reason reaches the caller's log.

import fs from 'node:fs';

let browser = null;

// The browser the check runs. It is its own process group, so a check that ends at its deadline kills it by hand.
export function trackBrowser(pid, profile) {
  browser = { pid, profile };
}

export function parseDeadline(text) {
  if (!/^[1-9][0-9]*$/.test(text)) {
    throw new Error(`the deadline is '${text}', not a time in epoch milliseconds`);
  }
  return Number(text);
}

// The time left before the deadline, at least 1, as the timeout of a call that blocks the event loop.
export function msUntil(deadline) {
  return Math.max(1, deadline - Date.now());
}

// At the deadline: `report` writes the reason, then the browser is killed and the process exits 1. Returns the call
// that disarms it, for a check that has its verdict.
export function armDeadline(deadline, report) {
  const timer = setTimeout(() => {
    report();
    if (browser) {
      try {
        process.kill(-browser.pid, 'SIGKILL');
        fs.rmSync(browser.profile, { recursive: true, force: true, maxRetries: 3 });
      } catch (error) {
        console.error(`the browser was not cleaned up: ${error.message}`);
      }
    }
    process.exit(1);
  }, msUntil(deadline));
  return () => clearTimeout(timer);
}
