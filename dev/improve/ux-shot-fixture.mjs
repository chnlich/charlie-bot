// The access gate that the screenshot driver's tests serve: a local server that answers 401 to a request without the
// key, and the chat page to a request with it. The browser-free tests in ux-shot.test.mjs and the pinned-Chrome tests
// in ux-shot-browser.test.mjs both serve it.

import http from 'node:http';

export const KEY = 'test-access-key';

// Resolves to a listening server on a free local port. The caller closes it.
export function gatedServer() {
  const server = http.createServer((request, response) => {
    if (request.headers.authorization !== `Bearer ${KEY}`) {
      response.writeHead(401);
      response.end();
      return;
    }
    response.writeHead(200, { 'content-type': 'text/html' });
    response.end('<!doctype html><title>chat</title><p>chat</p>');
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
