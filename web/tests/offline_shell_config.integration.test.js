// The stored shell through a config change, in a headless Chrome with the real offline shell worker: a reload after the
// change opens the page the server renders now, not the one the worker stored. CHARLIEBOT_TEST_CHROME_BIN names the
// Chrome binary.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {openPage, until} = require('./session_page_fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');

const WORKER = fs.readFileSync(path.join(__dirname, '..', 'static', 'js', 'offline-shell-worker.js'), 'utf8');

let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'shell-config-chrome-'));
  chrome = await launchChrome(profileDir, '800,600', ['--mute-audio']);
});

after(async () => {
  if (chrome) await stopChrome(chrome);
  if (profileDir) fs.rmSync(profileDir, {recursive: true, force: true});
});

// A page that renders the server's model label and warms the worker with its config, as the chat page does.
function pageHtml(config) {
  return `<!doctype html><h1 style="font-family: sans-serif">${config.label}</h1><script>
navigator.serviceWorker.register('/offline-shell-worker.js', {scope: '/?session='});
navigator.serviceWorker.ready.then((registration) => {
  const channel = new MessageChannel();
  channel.port1.onmessage = () => { window.warmed = true; };
  registration.active.postMessage(
      {type: 'warm', copies: [], files: [], config: '${config.fingerprint}'}, [channel.port2]);
});
</script>`;
}

test('a reload after a config change shows the current model name, not the stored shell\'s', async () => {
  let config = {fingerprint: 'first', label: 'model-c (not in config)'};
  const server = http.createServer((req, res) => {
    const headers = {'X-Asset-Version': 'v1', 'X-Shell-Config': config.fingerprint};
    if (req.url === '/offline-shell-worker.js') {
      res.writeHead(200, {'Content-Type': 'text/javascript'});
      res.end(`const WORKER_CONFIG = {version: 'v1', enabled: true};\n${WORKER}`);
    } else if (req.headers['service-worker-navigation-preload']) {
      res.writeHead(204, headers);
      res.end();
    } else {
      res.writeHead(200, {...headers, 'Content-Type': 'text/html; charset=utf-8'});
      res.end(pageHtml(config));
    }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const page = await openPage(chrome.cdp, `http://127.0.0.1:${server.address().port}/?session=a`,
        {width: 800, height: 600});
    await until(() => page.evaluate('window.warmed === true'), 'the worker to store the shell');
    config = {fingerprint: 'second', label: 'Model C'};
    await page.evaluate('window.beforeReload = true');
    await page.send('Page.reload');
    await until(() => page.evaluate('!window.beforeReload && Boolean(document.querySelector("h1"))'),
        'the reloaded page');

    await saveProofScreenshot(page);
    assert.equal(await page.evaluate('document.querySelector("h1").textContent'), 'Model C');
  } finally {
    server.closeAllConnections();
    server.close();
  }
});
