// The chat document record: the session's page and read requests, in time order, with only the recorded wire headers.
// A record that copied the Cookie would keep the access key in the open's JSON.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { documentRecords } from './document-record.mjs';

const ORIGIN = 'https://localhost:34803';
const SESSION = '00105fd4-7572-4797-96d8-5e8b9570cd84';

// A tab record with the fields documentRecords reads, from `[requestId, request, wire]` entries.
function tabRecord(entries) {
  return {
    requests: new Map(entries.map(([id, request]) => [id, request])),
    wireHeaders: new Map(entries.filter(([, , wire]) => wire !== undefined).map(([id, , wire]) => [id, wire])),
  };
}

function request(method, url, startAt, extra = {}) {
  return { method, url, startAt, status: 200, wireStatus: null, fromDiskCache: false, fromServiceWorker: false, ...extra };
}

test('the session\'s page and read are recorded in time order, with the recorded wire headers and no cookie', () => {
  const page = tabRecord([
    ['1', request('GET', `${ORIGIN}/?session=${SESSION}`, 2000, { status: 200, wireStatus: 304, fromDiskCache: true }), {
      request: {
        'If-None-Match': '"abc-br"',
        'Accept-Encoding': 'gzip, deflate, br, zstd',
        Cookie: 'charliebot_access_key=the-key',
      },
      response: { ETag: '"abc-br"', 'Content-Encoding': 'br', Vary: 'Accept-Encoding', 'Set-Cookie': 'x=1' },
      servedFromMemoryCache: false,
    }],
    ['2', request('GET', `${ORIGIN}/api/sessions/${SESSION}/events?limit=40`, 1000)],
    ['3', request('GET', `${ORIGIN}/?session=another-session`, 1500)],
    ['4', request('POST', `${ORIGIN}/api/sessions/${SESSION}/read?page_dot=true`, 3000, { status: 200 })],
  ]);
  const worker = tabRecord([]);

  const records = documentRecords({ tab: page, worker }, SESSION);

  assert.deepEqual(records.map((record) => record.path), [`/?session=${SESSION}`, `/api/sessions/${SESSION}/read?page_dot=true`]);
  assert.deepEqual(records[0].requestHeaders, { 'if-none-match': '"abc-br"', 'accept-encoding': 'gzip, deflate, br, zstd' });
  assert.deepEqual(records[0].responseHeaders, { etag: '"abc-br"', 'content-encoding': 'br', vary: 'Accept-Encoding' });
  assert.equal(records[0].wireStatus, 304);
  assert.equal(records[0].fromDiskCache, true);
  assert.equal(records[1].requestHeaders, null, 'a request Chrome reported no headers for has a null record');
});

test('a service worker request for the session joins the page\'s records at its own time', () => {
  const page = tabRecord([['1', request('GET', `${ORIGIN}/?session=${SESSION}`, 2000, { fromServiceWorker: true })]]);
  const worker = tabRecord([['w1', request('GET', `${ORIGIN}/?session=${SESSION}`, 1900), {
    request: { 'If-None-Match': '"abc-br"' }, response: null, servedFromMemoryCache: true,
  }]]);

  const records = documentRecords({ tab: page, worker }, SESSION);

  assert.deepEqual(records.map((record) => record.source), ['service-worker', 'page']);
  assert.equal(records[0].fromMemoryCache, true);
  assert.equal(records[0].responseHeaders, null);
});
