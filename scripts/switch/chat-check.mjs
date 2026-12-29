// The chat action of the switch's ready checks: one message typed in the page's composer and the session's web reply
// read back from the page, in headless Chrome over the DevTools pipe.
//
//   CHARLIEBOT_ACCESS_KEY=<key> node scripts/switch/chat-check.mjs <base url> <session id> <message> <mark> <out file> <deadline ms>
//
// The page is the one a person uses. The browser is signed in the way the user's browser is: a bearer request earns
// the server's own login cookie, which Chrome keeps for the origin, and the access key is put in the page origin's
// localStorage before any page script runs, so the page's own same-origin requests carry it. The check then types
// into #msg-input, clicks #send-btn, and waits in the page's default view until it shows, below the sent message
// that holds <mark>, a web reply bubble (`charliebot web reply`) whose text holds HELLO, compared without case. No other row counts: not the turn's output,
// its thinking, an error row or the sent message. It writes {"answer": "<text>"} to the out file and prints the
// answer's first line. A page that raises an uncaught script error, shows the access-key login page, or shows no such
// reply by the deadline fails with a reason on stderr and exits 1.
//
// <deadline ms> is the time, in epoch milliseconds, by which the check ends itself (scripts/action-deadline.mjs),
// whatever it is doing then: starting Chrome, waiting on a page that does not answer, or reading the reply. The wait
// for the reply ends 1.5 s earlier, which leaves time to read why none came. The reason names the check's last step, the
// host's load average, what the page held, and the output of a refused `web reply` command when the session recorded
// one.
//
// An earlier switch's reply in a reopened session sits above that message, so it does not count.
//
// The message's request id is `switch-chat-check:<session id>:<mark>`. With it, on a session whose status checks are off, the
// server sends the turn no web follow-up prompt and leaves the reply without an unread mark.
//
// Chrome resolves from LIVE_SHOT_CHROME, then the newest Playwright Chromium under ~/.cache/ms-playwright, then
// `chromium`, `chromium-browser` and `google-chrome`. The key travels in the environment, as it does for scripts/live-shot.mjs.

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { armDeadline, msUntil, parseDeadline, trackBrowser } from '../action-deadline.mjs';

const [baseUrl, sessionId, message, mark, outFile, deadlineText] = process.argv.slice(2);
const key = process.env.CHARLIEBOT_ACCESS_KEY || '';
if (!baseUrl || !sessionId || !message || !mark || !outFile || !deadlineText) {
  console.error('usage: chat-check.mjs <base url> <session id> <message> <mark> <out file> <deadline ms>');
  process.exit(2);
}
if (!key) {
  console.error('chat-check: CHARLIEBOT_ACCESS_KEY is not set');
  process.exit(1);
}
const DEADLINE = parseDeadline(deadlineText);
const REPLY_DEADLINE = DEADLINE - 1500;
const STARTED = Date.now();
const EXPECTED_WORD = 'hello';

function chromeBinary() {
  const candidates = [];
  if (process.env.LIVE_SHOT_CHROME) {
    candidates.push(process.env.LIVE_SHOT_CHROME);
  } else {
    for (const name of ['google-chrome', 'chromium-browser', 'chromium']) {
      const found = spawnSync('sh', ['-c', `command -v ${name}`], { encoding: 'utf8' });
      if (found.status === 0 && found.stdout.trim()) candidates.push(found.stdout.trim());
    }
    const cache = path.join(os.homedir(), '.cache', 'ms-playwright');
    if (fs.existsSync(cache)) {
      for (const entry of fs.readdirSync(cache).filter((name) => name.startsWith('chromium-')).sort()) {
        for (const layout of ['chrome-linux', 'chrome-linux64']) {
          candidates.push(path.join(cache, entry, layout, 'chrome'));
        }
      }
    }
  }
  for (const candidate of candidates.reverse()) {
    if (fs.existsSync(candidate) && fs.statSync(candidate).mode & 0o111) {
      const version = spawnSync(candidate, ['--version'], { encoding: 'utf8', timeout: msUntil(DEADLINE) });
      if (version.error?.code === 'ETIMEDOUT') throw new Error(noReply());
      if (version.status === 0) return candidate;
    }
  }
  throw new Error('no Chrome binary: set LIVE_SHOT_CHROME to one');
}

class Cdp {
  constructor(writable, readable) {
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.buffer = '';
    this.writable = writable;
    readable.setEncoding('utf8');
    readable.on('data', (chunk) => {
      this.buffer += chunk;
      for (;;) {
        const end = this.buffer.indexOf('\0');
        if (end < 0) return;
        const message = JSON.parse(this.buffer.slice(0, end));
        this.buffer = this.buffer.slice(end + 1);
        if (message.id === undefined) {
          this.listeners.get(message.method)?.(message);
          continue;
        }
        const waiter = this.pending.get(message.id);
        this.pending.delete(message.id);
        if (message.error) waiter.reject(new Error(`${waiter.method}: ${message.error.message}`));
        else waiter.resolve(message.result ?? {});
      }
    });
  }
  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const message = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.writable.write(`${JSON.stringify(message)}\0`);
    });
  }
  on(method, listener) {
    this.listeners.set(method, listener);
  }
  close() {
    for (const waiter of this.pending.values()) waiter.reject(new Error(`${waiter.method}: the browser closed`));
    this.pending.clear();
    this.writable.destroy();
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// The output of the session's last `web reply` command that posted nothing, or '' when it recorded none.
async function refusedReply(page) {
  const evaluated = await page.send('Runtime.evaluate', {
    expression: `fetch('/api/sessions/' + encodeURIComponent(${JSON.stringify(sessionId)}) + '/bootstrap')
      .then((response) => response.json())
      .then((body) => [...(body.messages || []), body.pending_draft]
        .flatMap((message) => (message && message.tools) || [])
        .filter((tool) => JSON.stringify(tool.input ?? '').includes('web reply'))
        .map((tool) => String(tool.output ?? '').replace(/\\s+/g, ' ').trim())
        .filter((output) => output && !/"posted": ?true/.test(output))
        .pop() || '')`,
    awaitPromise: true,
    returnByValue: true,
  });
  if (evaluated.exceptionDetails) {
    return `unread: ${evaluated.exceptionDetails.exception?.description ?? evaluated.exceptionDetails.text}`;
  }
  return String(evaluated.result?.value ?? '').slice(0, 300);
}

// The host's load average, which a timeout's message names, as ready-actions.sh's timeout_words prints it.
function loadAverage() {
  try {
    return fs.readFileSync('/proc/loadavg', 'utf8').trim().split(/\s+/).slice(0, 3).join(' ');
  } catch {
    return 'unavailable';
  }
}

// What the check is doing, and what its last read of the page held; a missing reply's reason names both.
let step = 'starting Chrome';
let lastPoll = '';
const navigations = [];

function noReply(refused = '') {
  return `the page showed no web reply holding HELLO within ${Date.now() - STARTED} ms`
    + ` (step: ${step}, loadavg ${loadAverage()}) (${lastPoll || 'no page state'})`
    + ` navigations=${JSON.stringify(navigations.slice(-4))}`
    + (refused ? ` refused reply: ${refused}` : '');
}

async function launch(binary) {
  // The page stores the access key in the profile, so the profile is in memory.
  const profile = fs.mkdtempSync('/dev/shm/chat-check-');
  const child = spawn(binary, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run',
    '--no-default-browser-check', '--disable-background-networking', '--disable-component-update', '--disable-sync',
    '--metrics-recording-only', '--password-store=basic', '--use-mock-keychain',
    `--user-data-dir=${profile}`, '--remote-debugging-pipe', 'about:blank',
  ], { detached: true, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'] });
  child.stdio[3].on('error', () => {});
  child.stdio[4].on('error', () => {});
  const exited = new Promise((resolve) => {
    child.once('exit', resolve);
    child.once('error', resolve);
  });
  trackBrowser(child.pid, profile);
  const cdp = new Cdp(child.stdio[3], child.stdio[4]);
  const failed = new Promise((_, reject) => {
    child.once('exit', (code, signal) => reject(new Error(`the browser exited (${code ?? signal}) before its pipe answered`)));
  });
  failed.catch(() => {});
  await Promise.race([cdp.send('Browser.getVersion'), failed]);
  return {
    cdp,
    async close() {
      try {
        process.kill(-child.pid, 'SIGKILL');
      } catch (error) {
        if (error.code !== 'ESRCH') throw error;
      }
      await exited;
      cdp.close();
      fs.rmSync(profile, { recursive: true, force: true });
    },
  };
}

async function readPage(cdp, cdpSessionId) {
  const evaluated = await cdp.send('Runtime.evaluate', {
    expression: `(() => {
      const input = document.getElementById('msg-input');
      const rows = [...document.querySelectorAll('#messages [data-message-role]')];
      const sentAt = rows.findIndex((row) => row.dataset.messageRole === 'user'
        && row.textContent.includes(${JSON.stringify(mark)}));
      const replies = (sentAt < 0 ? [] : rows.slice(sentAt + 1))
        .filter((row) => row.dataset.messageRole === 'web_reply')
        .flatMap((row) => [...row.querySelectorAll('.prose-msg')])
        .filter((body) => body.getClientRects().length > 0)
        .map((body) => body.innerText.trim());
      return {
        hasComposer: !!input,
        replies,
        url: location.href,
        // The server's login page names its key field k; the app's own page keeps a hidden auth-key-input in its
        // auth overlay, which auth-overlay's computed display tells apart.
        login: !!document.getElementById('k'),
        overlay: (() => {
          const el = document.getElementById('auth-overlay');
          return !!el && getComputedStyle(el).display !== 'none';
        })(),
        messages: (document.getElementById('messages')?.innerText || '').replace(/\\s+/g, ' ').slice(0, 200),
        streaming: (document.getElementById('streaming-content')?.innerText || '').trim().slice(0, 80),
      };
    })()`,
    returnByValue: true,
  }, cdpSessionId);
  if (evaluated.exceptionDetails) {
    throw new Error(`reading the page threw: ${evaluated.exceptionDetails.text}`);
  }
  return evaluated.result.value;
}

function fail(error) {
  console.error(`chat-check: ${error.message}`);
  process.exitCode = 1;
}

async function main() {
  const browser = await launch(chromeBinary());
  const pageErrors = [];
  try {
    step = 'signing in';
    const { targetId } = await browser.cdp.send('Target.createTarget', { url: 'about:blank' });
    const attached = await browser.cdp.send('Target.attachToTarget', { targetId, flatten: true });
    const cdpSessionId = attached.sessionId;
    const page = { send: (method, params = {}) => browser.cdp.send(method, params, cdpSessionId) };
    for (const method of ['Page.enable', 'Runtime.enable', 'Network.enable', 'Log.enable']) {
      await page.send(method);
    }
    browser.cdp.on('Page.frameNavigated', (event) => {
      if (event.sessionId === cdpSessionId && event.params.frame.parentId === undefined) {
        navigations.push(event.params.frame.url);
      }
    });
    browser.cdp.on('Runtime.exceptionThrown', (event) => {
      if (event.sessionId === cdpSessionId) pageErrors.push(event.params.exceptionDetails);
    });
    const origin = new URL(baseUrl).origin;
    // Sign in the way the user's browser is signed in: a static file gives the page an origin on the server, a bearer
    // request earns the server's own login cookie for it, and the access key waits in localStorage for the page's own
    // requests. The cookie the server sets (login_cookie.rs) is HttpOnly, so only the browser's cookie store holds it.
    await page.send('Page.navigate', { url: `${baseUrl}/static/css/styles.css` });
    for (let attempt = 0; attempt < 40; attempt += 1) {
      try {
        await page.send('Runtime.evaluate', { expression: '1', returnByValue: true });
        break;
      } catch {
        await sleep(250);
      }
    }
    const signedIn = await page.send('Runtime.evaluate', {
      expression: `fetch('/api/auth/status', {headers: {Authorization: 'Bearer ' + ${JSON.stringify(key)}}})
        .then((response) => response.status)`,
      awaitPromise: true,
    });
    if (signedIn.result?.value !== 200) {
      throw new Error(`the sign-in request answered ${JSON.stringify(signedIn.result?.value ?? signedIn)}`);
    }
    // The cookie the status answer set opens the page's own requests: a fetch with no header of its own must pass.
    const probe = await page.send('Runtime.evaluate', {
      expression: `fetch('/api/sessions/').then((response) => response.status)`,
      awaitPromise: true,
    });
    if (probe.result?.value !== 200) {
      throw new Error(`the sign-in did not take: a bare request answered ${JSON.stringify(probe.result?.value ?? probe)}`);
    }
    await page.send('Page.addScriptToEvaluateOnNewDocument', {
      source: `if (location.origin === ${JSON.stringify(origin)}) {
        localStorage.setItem('charliebot_access_key', ${JSON.stringify(key)});
      }`,
    });
    step = 'opening the page';
    await page.send('Page.navigate', { url: `${baseUrl}/?session=${encodeURIComponent(sessionId)}` });
    let sent = false;
    let lastSend = '';
    let answer = '';
    step = 'waiting for the reply';
    while (Date.now() <= REPLY_DEADLINE) {
      const pageState = await readPage(browser.cdp, cdpSessionId);
      if (pageState.login) {
        throw new Error('the page shows the access-key login page');
      }
      if (pageState.overlay) {
        throw new Error('the page shows its access-key overlay');
      }
      if (!sent && pageState.hasComposer) {
        // The page's scripts and socket open after the load event; a send before they exist is lost, so the click
        // repeats until the composer clears, which sendMessage does only once it took the message.
        const typedResult = await page.send('Runtime.evaluate', {
          expression: `(() => {
            if (typeof sendMessage !== 'function') return 'no-send-fn';
            const input = document.getElementById('msg-input');
            const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
            setter.call(input, ${JSON.stringify(message)});
            input.dispatchEvent(new Event('input', { bubbles: true }));
            // The send takes its request id from crypto.randomUUID during the click; this one marks the check.
            const randomUUID = crypto.randomUUID;
            crypto.randomUUID = () => ${JSON.stringify(`switch-chat-check:${sessionId}:${mark}`)};
            try {
              document.getElementById('send-btn').click();
            } finally {
              crypto.randomUUID = randomUUID;
            }
            return input.value === '' ? 'sent' : 'kept';
          })()`,
          returnByValue: true,
        });
        if (typedResult.exceptionDetails) {
          throw new Error(`typing the message threw: ${typedResult.exceptionDetails.text}`);
        }
        lastSend = String(typedResult.result?.value ?? '');
        if (lastSend === 'sent') sent = true;
      }
      const reply = pageState.replies.find((text) => text.toLowerCase().includes(EXPECTED_WORD));
      if (sent && reply !== undefined) {
        answer = reply;
        break;
      }
      lastPoll = JSON.stringify({
        hasComposer: pageState.hasComposer, replies: pageState.replies, lastSend,
        url: pageState.url, messages: pageState.messages, streaming: pageState.streaming,
      });
      await sleep(500);
    }
    if (!answer) {
      step = 'reading why no reply came';
      throw new Error(noReply(await refusedReply(page)));
    }
    if (pageErrors.length > 0) {
      const first = pageErrors[0];
      const detail = first?.exception?.description ?? first?.text ?? 'unknown error';
      throw new Error(`the page raised an uncaught script error: ${String(detail).split('\n')[0]}`);
    }
    fs.mkdirSync(path.dirname(outFile), { recursive: true });
    fs.writeFileSync(outFile, JSON.stringify({ answer }));
    console.log(`chat-check: the page shows the web reply: ${answer.split('\n')[0].slice(0, 80)}`);
  } catch (error) {
    // The reason is written before the browser closes, which a busy host can make slow.
    fail(error);
  } finally {
    disarm();
    await browser.close();
  }
}

const disarm = armDeadline(DEADLINE, () => console.error(`chat-check: ${noReply()}`));
try {
  await main();
} catch (error) {
  disarm();
  fail(error);
}
