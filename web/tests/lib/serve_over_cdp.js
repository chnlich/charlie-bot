// Answers a page tab's requests over the DevTools pipe instead of the loopback socket. Chrome aborts in-flight socket
// loads with net::ERR_NETWORK_CHANGED when an interface or address of the host changes (on a host that runs
// containers, every container start and stop does), and a page that loses one script boots without it. A request
// answered through the Fetch domain uses no socket.

// Routes each request of the page under `origin` to `handler`, an http server's request listener. The handler sees the
// method and the path with its query, and answers with writeHead and end; it may answer later or never. A request body
// is not passed on. destroy() in place of end fails the request, as a cut connection does. Tabs the page opens are not
// routed.
async function serveOverCdp(chrome, page, origin, handler) {
  chrome.cdp.onMessage(({sessionId, method, params}) => {
    if (sessionId !== page.sessionId || method !== 'Fetch.requestPaused') return;
    let status = 200;
    let headers = {};
    handler({method: params.request.method, url: params.request.url.slice(origin.length)}, {
      writeHead(code, given = {}) {
        status = code;
        headers = given;
      },
      destroy() {
        page.send('Fetch.failRequest', {requestId: params.requestId, errorReason: 'ConnectionReset'});
      },
      end(body = '') {
        page.send('Fetch.fulfillRequest', {
          requestId: params.requestId,
          responseCode: status,
          responseHeaders: Object.entries(headers).map(([name, value]) => ({name, value: String(value)})),
          body: Buffer.from(body).toString('base64'),
        });
      },
    });
  });
  await page.send('Fetch.enable', {patterns: [{urlPattern: `${origin}/*`}]});
}

module.exports = {serveOverCdp};
