// The served asset token, and the versioned static paths of a page's expected list that carry it.
//
// The served build names one asset token, `{git_version}-{asset_tree_digest}` (rust/crates/runtime/services/src/
// templating.rs, `static_asset_version`). The server sends that token as the X-Asset-Version header on each answer of
// a mounted static tree (rust/crates/app/server/src/routes/mod.rs, `stamp_asset_version`). A versioned static path is
// a /static path with a `v` query parameter, and its token is that parameter's value. The served page names the served
// token in its script tags, so an expected path with another token is never requested and its navigation never settles.
//
// A capture's paths carry the token of the build that recorded them. This module replaces that token with the served
// token, and it refuses an expected list that names any other token. Unversioned paths and the status path pass
// through unchanged.
import http from 'node:http';

const CAPTURE_BASE = 'http://capture.invalid';
const ASSET_VERSION_HEADER = 'x-asset-version';

// The token that a versioned static path names, or null for any other path.
export function assetTokenOf(requestPath) {
  const url = new URL(requestPath, CAPTURE_BASE);
  if (!url.pathname.startsWith('/static/') || !url.searchParams.has('v')) return null;
  return url.searchParams.get('v');
}

// The path with its token replaced by the served token. A path that names no token is returned unchanged.
export function withServedToken(requestPath, servedToken) {
  if (assetTokenOf(requestPath) === null) return requestPath;
  const url = new URL(requestPath, CAPTURE_BASE);
  url.searchParams.set('v', servedToken);
  return `${url.pathname}${url.search}`;
}

// The fetch list with each versioned path carrying the served token. The other items keep their path and type.
export function servedItemsOf(items, servedToken) {
  return items.map((item) => ({ ...item, path: withServedToken(item.path, servedToken) }));
}

// Returns the expected list when each of its versioned paths names the served token. Otherwise it throws, and the
// error names the first path that names another token.
export function checkExpectedTokens(expected, servedToken) {
  for (const requestPath of expected) {
    const token = assetTokenOf(requestPath);
    if (token !== null && token !== servedToken) {
      throw new Error(`the expected path ${requestPath} names token ${token}, which the served tree does not serve; `
        + `it serves ${servedToken}`);
    }
  }
  return expected;
}

// The served token, read from the X-Asset-Version header of a /static answer. The probe is the first versioned static
// path of the fetch list, without its query, so the probe names no token. An answer from a mounted static tree carries
// the header whatever the file's status, so the probe drops the body. A probe answer without the header throws.
export function servedAssetTokenOf({ target, accessKey }, items) {
  const probe = items.find((item) => assetTokenOf(item.path) !== null);
  if (probe === undefined) {
    throw new Error('the capture names no versioned static path, so it names no served asset token to read');
  }
  const probePath = new URL(probe.path, CAPTURE_BASE).pathname;
  return new Promise((resolve, reject) => {
    // A per-call client: `agent: false` opens one connection for this request and leaves no pool behind.
    const req = http.request({
      host: target.host,
      port: target.port,
      method: 'GET',
      path: probePath,
      agent: false,
      headers: { Authorization: `Bearer ${accessKey}` },
    }, (res) => {
      res.resume();
      const token = res.headers[ASSET_VERSION_HEADER];
      if (token === undefined) {
        reject(new Error(`the served tree sent no ${ASSET_VERSION_HEADER} header on ${probePath} `
          + `(HTTP ${res.statusCode})`));
        return;
      }
      resolve(token);
    });
    req.on('error', reject);
    req.end();
  });
}
