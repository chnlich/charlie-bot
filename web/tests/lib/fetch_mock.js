// ---------------------------------------------------------------------------
// fetch stand-ins for the node --test vm suites. jsonResponse builds the Response-shaped object a stub resolves
// to; createFetchMock wraps a responder so each call is recorded as [url, options] before it is answered.
// ---------------------------------------------------------------------------

// A fetch Response carrying `body` as JSON. ok follows the status, which is 200 unless given.
function jsonResponse(body, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
    text: async () => JSON.stringify(body),
  };
}

// The fetch a suite assigns as a global. Each call is recorded in `calls` as [url, options], then answered by
// respond(url, options). The stub always returns a promise, as fetch does.
function createFetchMock(respond) {
  const calls = [];
  const fetch = async (url, options) => {
    calls.push([url, options]);
    return respond(url, options);
  };
  return {fetch, calls};
}

module.exports = {jsonResponse, createFetchMock};
