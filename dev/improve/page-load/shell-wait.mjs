// The wait for a first visit to store its page shell. A repeat row's measured load starts once the shell of the running
// release is stored, so the load does not wait on the service worker's download of that shell. The condition is the
// poor-network warm check (dev/poor-network/open.mjs): a page that carries the shell reports its warm and its on-demand
// store on the window. A page that carries no shell stores none, so its wait is null.
import { reportOnWindow, WARM_REPORT_INIT, warmFailure } from '../../poor-network/open.mjs';
import { OFFLINE_SHELL_WARM_EVENT } from '../../poor-network/worker-records.mjs';
import { MODE } from './navigation-records.mjs';

// The bound of the wait: the poor-network warm's bound. A shell that is not stored by then refuses the repetition.
export const SHELL_WAIT_TIMEOUT_MS = 300000;

// The init script each tab adds before its page's scripts, so the warm and the on-demand store report on the window.
export const SHELL_REPORT_INIT = WARM_REPORT_INIT;

// Waits until the page's shell is stored. Returns the wait in ms, or null when the page carries no shell. Throws when
// the shell is not stored within `timeoutMs` or its store reports a failure, so the run never measures that load.
export async function waitForStoredShell(tab, where, timeoutMs = SHELL_WAIT_TIMEOUT_MS) {
  const carriesShell = await tab.evaluate(
    `document.documentElement.outerHTML.includes(${JSON.stringify(OFFLINE_SHELL_WARM_EVENT)})`,
  );
  if (!carriesShell) {
    return null;
  }
  const started = Date.now();
  const report = await reportOnWindow(tab, '__warmReport', timeoutMs);
  const filesStored = report === null || report.stored !== true
    ? null
    : await reportOnWindow(tab, '__filesStored', timeoutMs - (Date.now() - started));
  const failure = warmFailure({ carriesShell, caseName: where, report, filesStored });
  if (failure !== null) {
    throw new Error(
      `the page shell of ${where} is not stored, so this repetition is refused `
      + `(wait bound ${timeoutMs} ms): ${failure}`,
    );
  }
  return Date.now() - started;
}

// One repeat row's visits: the unmeasured first visit, the wait for its stored shell, then the measured repeat load.
// The wait runs outside the measured load; the measured trace carries its time as `shell_wait_ms`.
export async function repeatVisit({ navigate, tab, url, expected, where, timeoutMs = SHELL_WAIT_TIMEOUT_MS }) {
  const unmeasured = await navigate(url, expected, MODE.repeatPrime);
  const shellWaitMs = await waitForStoredShell(tab, where, timeoutMs);
  const measured = await navigate(url, expected, MODE.repeat);
  return [unmeasured, { ...measured, shell_wait_ms: shellWaitMs }];
}

// The sample of a trace that carries a shell wait: the wait in `shell_wait_ms`, null for a page without a shell.
export function withShellWait(sample, trace) {
  if (trace.shell_wait_ms === undefined) {
    return sample;
  }
  return { ...sample, shell_wait_ms: trace.shell_wait_ms };
}
