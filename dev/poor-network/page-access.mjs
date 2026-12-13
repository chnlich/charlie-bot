// The access key a bench tab's page holds, and how the page holds it. The web client reads its key from localStorage in
// two places (web/static/js/config.js): its fetch wrapper sends the key as an Authorization header, and every WebSocket
// URL carries it as a token. Two of the browser's stores keep what the page sends: the offline shell's worker stores a
// request it caches together with the request's headers, and localStorage is written to the profile's files. So the
// bench keeps the key out of both. The page reads it from memory, the fetch wrapper's header is removed before the
// request leaves the page, and the access-key cookie that tabs.mjs sets authenticates the page's HTTP requests. The
// WebSocket keeps its token, which the page reads from memory.

// The name the web client reads its access key under, and the name of the cookie the server reads it from.
export const ACCESS_KEY_NAME = 'charliebot_access_key';

// The script a document runs before its own scripts. It is a string, so the page evaluates it; nothing it does reaches
// the profile's files.
export function pageAccessScript(accessKey) {
  return `(() => {
    const name = ${JSON.stringify(ACCESS_KEY_NAME)};
    const key = ${JSON.stringify(accessKey)};
    const getItem = Storage.prototype.getItem;
    Storage.prototype.getItem = function (item) {
      return this === localStorage && item === name ? key : getItem.call(this, item);
    };
    const fetchNative = window.fetch;
    window.fetch = function (input, init) {
      if (init && init.headers !== undefined) {
        const headers = new Headers(init.headers);
        headers.delete('Authorization');
        init = {...init, headers};
      }
      return fetchNative.call(this, input, init);
    };
  })();`;
}
