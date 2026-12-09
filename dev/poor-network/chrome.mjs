// Chrome for the bench: a headless Chromium that speaks the DevTools protocol over a pipe (fd 3 and fd 4), so the bench
// needs no WebSocket client and no npm package. Every browser connection goes through the shaping proxy.

import { spawn } from 'node:child_process';
import fs from 'node:fs';

import { chromeBinary } from './chrome-binary.mjs';
import { trackLive } from './live.mjs';
import { redactNetLog } from './netlog-redact.mjs';

// The Chrome binary the bench drives. The rule is in chrome-binary.mjs; run.sh resolves the same binary before the
// trial starts, because the trial replaces HOME for its own tree.
export { chromeBinary };

const CHROME_FLAGS = [
  '--headless=new',
  '--no-sandbox',
  '--disable-gpu',
  '--no-first-run',
  '--no-default-browser-check',
  '--disable-background-networking',
  '--disable-component-update',
  '--disable-sync',
  '--disable-default-apps',
  '--disable-domain-reliability',
  '--disable-client-side-phishing-detection',
  '--safebrowsing-disable-auto-update',
  '--metrics-recording-only',
  '--password-store=basic',
  '--use-mock-keychain',
  // The HTTP proxy deadline must span the host's first post-restore SYN retry in this 30 s blackout.
  '--force-fieldtrials=NetAdaptiveProxyConnectionTimeout/PoorNetwork',
  '--force-fieldtrial-params=NetAdaptiveProxyConnectionTimeout.PoorNetwork:' +
    'min_proxy_connection_timeout_seconds/90/max_proxy_connection_timeout_seconds/90',
  '--disable-features=Translate,OptimizationHints,MediaRouter,AutofillServerCommunication,' +
    'CertificateTransparencyComponentUpdater',
  // The loopback bypass would send the bench's own host past the proxy, so it is cleared.
  '--proxy-bypass-list=<-loopback>',
  '--window-size=1440,900',
];

// The error a DevTools call fails with when the bench closes its browser on purpose. A caller that starts such a call
// logs it by name; any other failure of the call means the browser died.
export class BrowserTeardownError extends Error {
  constructor(method) {
    super(`${method}: the browser was closed by the bench teardown`);
    this.name = 'BrowserTeardownError';
  }
}

// The DevTools protocol over the pipe: one JSON message per NUL-terminated frame in each direction.
export class CdpConnection {
  #writable;
  #readable;
  #nextId = 1;
  #pending = new Map();
  #listeners = new Set();
  #buffer = '';
  #closing = false;

  constructor(writable, readable) {
    this.#writable = writable;
    this.#readable = readable;
    readable.setEncoding('utf8');
    readable.on('data', (chunk) => this.#onData(chunk));
    // A browser that dies closes its pipe with calls still waiting; failing them here keeps the caller from hanging.
    readable.on('close', () => this.#failPending());
    // A child that exits with a call unread resets its pipe, and the reset is an 'error' event. With no listener that
    // event is uncaught, and the bench crashes.
    readable.on('error', (error) => this.#onPipeError(error));
    writable.on('error', (error) => this.#onPipeError(error));
  }

  // Fails every call still waiting. After beginTeardown() they fail as BrowserTeardownError; a pipe error gives its
  // message; otherwise the pipe closed under the bench, which is a browser that died.
  #failPending(cause = null) {
    for (const waiter of this.#pending.values()) {
      waiter.reject(this.#closing
        ? new BrowserTeardownError(waiter.method)
        : new Error(cause === null
          ? `${waiter.method}: the browser's DevTools pipe closed before it answered`
          : `${waiter.method}: the browser's DevTools pipe failed: ${cause.message}`));
    }
    this.#pending.clear();
  }

  // A pipe error fails the calls waiting on it. With no call waiting and no teardown, nothing else reports the error,
  // so it is logged.
  #onPipeError(error) {
    if (this.#pending.size === 0 && !this.#closing) {
      console.warn(`the browser's DevTools pipe failed: ${error.message}`);
    }
    this.#failPending(error);
  }

  // Marks the close as the bench's own. The pipe can close while Chrome exits, before Browser.close() reaches close(),
  // so the browser calls this before it sends the signal.
  beginTeardown() {
    this.#closing = true;
  }

  #onData(chunk) {
    this.#buffer += chunk;
    for (;;) {
      const end = this.#buffer.indexOf('\0');
      if (end < 0) {
        return;
      }
      const message = JSON.parse(this.#buffer.slice(0, end));
      this.#buffer = this.#buffer.slice(end + 1);
      if (message.id !== undefined) {
        const waiter = this.#pending.get(message.id);
        this.#pending.delete(message.id);
        if (message.error) {
          waiter.reject(new Error(`${waiter.method}: ${message.error.message}`));
        } else {
          waiter.resolve(message.result ?? {});
        }
      } else {
        for (const listener of this.#listeners) {
          listener(message);
        }
      }
    }
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.#nextId++;
    const message = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject, method });
      this.#writable.write(`${JSON.stringify(message)}\0`);
    });
  }

  onMessage(listener) {
    this.#listeners.add(listener);
  }

  // Destroys both pipe streams and fails every pending call. After the group kill a Chrome descendant that escaped it
  // (a crashpad handler) can hold the pipe's far end, so the streams never see EOF and the bench's process would never
  // drain; destroying them drops the handles.
  close() {
    this.beginTeardown();
    this.#failPending();
    this.#writable.destroy();
    this.#readable.destroy();
  }
}

// A page target: its session id and the DevTools calls the bench makes on it.
export class Page {
  constructor(cdp, sessionId, targetId) {
    this.cdp = cdp;
    this.sessionId = sessionId;
    this.targetId = targetId;
  }

  send(method, params = {}) {
    return this.cdp.send(method, params, this.sessionId);
  }

  async evaluate(expression) {
    const result = await this.send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (result.exceptionDetails) {
      const exception = result.exceptionDetails.exception?.description ?? result.exceptionDetails.text;
      throw new Error(`page script failed: ${exception}`);
    }
    return result.result.value;
  }
}

export class Browser {
  #child;
  #closed = false;
  #untrack = () => {};
  #cdp;
  #exited;
  #logFd;
  #netLogPath = null;

  constructor(child, cdp, exited, logFd) {
    // The browser registers itself while it runs, so a step that passes its cap can stop it (live.mjs, step-gate.mjs).
    this.#untrack = trackLive('chrome', () => this.close());
    this.#child = child;
    this.#cdp = cdp;
    this.#exited = exited;
    this.#logFd = logFd;
  }

  // Opens a page target. Its network and page events go to the listener that the page's owner registers. A background
  // target opens hidden, so the visible tab keeps its active state without an activation that has to reach this
  // target's document.
  async newPage({ background = false } = {}) {
    const { targetId } = await this.#cdp.send('Target.createTarget', { url: 'about:blank', background });
    const { sessionId } = await this.#cdp.send('Target.attachToTarget', { targetId, flatten: true });
    const page = new Page(this.#cdp, sessionId, targetId);
    await page.send('Page.enable');
    await page.send('Network.enable');
    await page.send('Runtime.enable');
    return page;
  }

  // Shows one page tab and hides the others, the way the window does for a background tab.
  async activate(page) {
    await this.#cdp.send('Target.activateTarget', { targetId: page.targetId });
  }

  onMessage(listener) {
    this.#cdp.onMessage(listener);
  }

  send(method, params = {}) {
    return this.#cdp.send(method, params);
  }

  // Sends a command to one of the browser's child sessions, such as a service worker target's.
  sendTo(sessionId, method, params = {}) {
    return this.#cdp.send(method, params, sessionId);
  }

  // Names the network log that close() redacts. launchBrowser calls it only after the launch succeeded.
  keepNetLog(netLogPath) {
    this.#netLogPath = netLogPath;
  }

  // Asks Chrome to shut down, so it writes its profile (localStorage and the HTTP cache) to disk, and waits for the exit.
  // A Chrome that does not answer in time is stopped by close().
  async shutdown() {
    // Chrome closes its pipe when it exits after Browser.close, so the teardown is marked before the call is sent.
    this.#cdp.beginTeardown();
    const answer = this.#cdp.send('Browser.close').catch((error) => {
      // Log the failed close call, whether Chrome closed its pipe as expected or failed another way.
      console.warn(`${error.message}; close() stops the browser`);
    });
    await Promise.race([answer, new Promise((resolve) => setTimeout(resolve, 5000))]);
    await Promise.race([this.#exited, new Promise((resolve) => setTimeout(resolve, 10000))]);
    await this.close();
  }

  // Stops Chrome and every process in its group. The bench calls it on every path, including a failed run.
  async close() {
    // Idempotent: a step that passed its cap stops the browser, and the step's own cleanup may run after that.
    if (this.#closed) {
      return;
    }
    this.#closed = true;
    this.#untrack();
    // Marked before the signal: the pipe can close while Chrome exits, and its pending calls then fail as a teardown.
    this.#cdp.beginTeardown();
    if (this.#child.exitCode === null && this.#child.signalCode === null) {
      try {
        process.kill(-this.#child.pid, 'SIGTERM');
      } catch (error) {
        if (error.code !== 'ESRCH') {
          throw error;
        }
      }
      const timer = setTimeout(() => {
        try {
          process.kill(-this.#child.pid, 'SIGKILL');
        } catch (error) {
          if (error.code !== 'ESRCH') {
            throw error;
          }
        }
      }, 3000);
      await this.#exited;
      clearTimeout(timer);
    }
    // A killed group can leave a child of Chrome behind; the group kill above reaches every process Chrome forked.
    try {
      process.kill(-this.#child.pid, 'SIGKILL');
    } catch (error) {
      if (error.code !== 'ESRCH') {
        throw error;
      }
    }
    // The dead browser can still answer nothing, so the pipe's pending calls fail and its handles go.
    this.#cdp.close();
    fs.closeSync(this.#logFd);
    // Chrome completes its network log when it exits. The redaction runs once: a repeated close returns at the guard
    // above.
    if (this.#netLogPath !== null) {
      await this.#exited;
      redactNetLog(this.#netLogPath);
    }
  }
}

// Starts Chrome with its proxy setting and returns once its DevTools pipe answers.
//
// `trustedSpki` is the base64 SHA-256 of the TLS front's public key. Chrome trusts that key as a person's browser
// trusts the Serve certificate: the certificate verifies with no error, so the HTTP cache stores the JSON answers and
// the page revalidates them with If-None-Match. Chrome stores no response that came over a certificate error, so
// --ignore-certificate-errors would leave every revalidating request a full 200. The allowlist needs --user-data-dir.
//
// `netLogPath`, when given, makes Chrome write its network log to that file, in the default capture mode, which leaves
// out cookies and credentials. Browser.close() then redacts the token values in that log (netlog-redact.mjs). Null
// leaves the network log off.
export async function launchBrowser({ binary, proxyPort, userDataDir, logPath, trustedSpki, netLogPath = null }) {
  fs.mkdirSync(userDataDir, { recursive: true });
  const log = fs.openSync(logPath, 'a');
  const netLogFlags = netLogPath === null ? [] : [`--log-net-log=${netLogPath}`, '--net-log-capture-mode=Default'];
  const args = [
    ...CHROME_FLAGS,
    ...netLogFlags,
    `--user-data-dir=${userDataDir}`,
    `--ignore-certificate-errors-spki-list=${trustedSpki}`,
    `--proxy-server=http://127.0.0.1:${proxyPort}`,
    '--remote-debugging-pipe',
    'about:blank',
  ];
  // Chrome's process-singleton socket lives under TMPDIR, and a sockaddr_un path is short. The trial points TMPDIR
  // into its tree, whose path grows with the caller's scratch; the caller's own TMPDIR is short and writable, so
  // run.sh passes it back here and Chrome keeps that socket under the limit.
  const env = { ...process.env };
  if (process.env.POOR_NETWORK_CHROME_TMPDIR) {
    env.TMPDIR = process.env.POOR_NETWORK_CHROME_TMPDIR;
  }
  const child = spawn(binary, args, {
    detached: true,
    env,
    stdio: ['ignore', log, log, 'pipe', 'pipe'],
  });
  // A spawn failure emits 'error' without 'exit', and close() waits on this promise on every path.
  const exited = new Promise((resolve) => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  const failed = new Promise((_, reject) => {
    child.once('error', reject);
    child.once('exit', (code, signal) => reject(new Error(`Chrome exited (${code ?? signal}) before its DevTools pipe answered`)));
  });
  // The race below handles a launch failure; an exit after launch is handled by Browser.close, not by this promise.
  failed.catch(() => {});
  const cdp = new CdpConnection(child.stdio[3], child.stdio[4]);
  const browser = new Browser(child, cdp, exited, log);
  let product;
  try {
    ({ product } = await Promise.race([browser.send('Browser.getVersion'), failed]));
  } catch (caught) {
    // A failed launch must not leave the detached child, its pipe or its log fd behind.
    await browser.close();
    throw caught;
  }
  browser.version = product;
  // Set only after the launch succeeded: the close() of a failed launch above must not redact the log.
  browser.keepNetLog(netLogPath);
  return browser;
}
