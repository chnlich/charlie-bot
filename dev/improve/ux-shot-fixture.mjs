// The access gate that the screenshot driver's tests serve: a local server that answers 401 to a request without the
// key, and a page to a request with it. The browser-free tests in ux-shot.test.mjs and the pinned-Chrome tests in
// ux-shot-browser.test.mjs both serve it.

import http from 'node:http';

export const KEY = 'test-access-key';

const CHAT_PAGE = '<!doctype html><title>chat</title><p>chat</p>';

// Half a second of silence as a WAV data URI, 8 kHz 8-bit mono: the audio control loads its metadata from it.
function silentWavDataUri() {
  const rate = 8000;
  const samples = rate / 2;
  const header = Buffer.alloc(44);
  header.write('RIFF', 0);
  header.writeUInt32LE(36 + samples, 4);
  header.write('WAVE', 8);
  header.write('fmt ', 12);
  header.writeUInt32LE(16, 16);
  header.writeUInt16LE(1, 20);
  header.writeUInt16LE(1, 22);
  header.writeUInt32LE(rate, 24);
  header.writeUInt32LE(rate, 28);
  header.writeUInt16LE(1, 32);
  header.writeUInt16LE(8, 34);
  header.write('data', 36);
  header.writeUInt32LE(samples, 40);
  return `data:audio/wav;base64,${Buffer.concat([header, Buffer.alloc(samples, 0x80)]).toString('base64')}`;
}

// A chat page in motion, as the freeze must hold it still: a header whose status icon spins and whose dot pulses, a
// transform transition that runs for 3 s from 300 ms after the load, a focused text input with its caret, and a native
// audio control that loads its metadata, which changes the control's state while the page settles.
export const MOTION_PAGE = `<!doctype html><title>chat</title>
<style>
  body { margin: 0; font: 14px sans-serif; }
  header { display: flex; align-items: center; gap: 8px; height: 40px; padding: 0 12px;
    background: #1e293b; color: #e2e8f0; }
  .spin { animation: spin 1s linear infinite; }
  .pulse { display: inline-block; width: 8px; height: 8px; border-radius: 50%; background: #60a5fa;
    animation: pulse 1.5s ease-in-out infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
  @keyframes pulse { 0%, 100% { opacity: 1; } 50% { opacity: 0.4; } }
  #slider { width: 40px; height: 20px; background: #38bdf8; transition: transform 3s linear; }
</style>
<header>
  <svg class="spin" width="16" height="16" viewBox="0 0 16 16">
    <path d="M8 1a7 7 0 1 0 7 7" fill="none" stroke="#e2e8f0" stroke-width="2"/>
  </svg>
  <span class="pulse"></span>
  <span>Thinking...</span>
</header>
<main>
  <input id="draft" value="draft">
  <div id="slider"></div>
  <audio controls preload="auto" src="${silentWavDataUri()}" style="width: 160px"></audio>
</main>
<script>
  document.getElementById('draft').focus();
  setTimeout(() => { document.getElementById('slider').style.transform = 'translateX(300px)'; }, 300);
</script>`;

// Resolves to a listening server on a free local port that serves PAGE, CHAT_PAGE by default. The caller closes it.
export function gatedServer(page = CHAT_PAGE) {
  const server = http.createServer((request, response) => {
    if (request.headers.authorization !== `Bearer ${KEY}`) {
      response.writeHead(401);
      response.end();
      return;
    }
    response.writeHead(200, { 'content-type': 'text/html' });
    response.end(page);
  });
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server)));
}

export function originOf(server) {
  return `http://127.0.0.1:${server.address().port}`;
}

// Resolves to a listening server that answers each path of PAGES with its HTML and every other path with 404. The
// fixtures of the first-screen check need no access gate. The caller closes it.
export function pageServer(pages) {
  const server = http.createServer((request, response) => {
    const html = pages[request.url];
    if (html === undefined) {
      response.writeHead(404);
      response.end();
      return;
    }
    response.writeHead(200, { 'content-type': 'text/html' });
    response.end(html);
  });
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server)));
}
