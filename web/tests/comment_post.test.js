const assert = require('node:assert/strict');
const test = require('node:test');

const { createVmContext } = require('./lib/static_sources');
const {jsonResponse} = require('./lib/fetch_mock');

// The page's localStorage is a double: the store reads and writes the Map behind it. `locks` is the page's
// navigator.locks double; without it the page has none.
function loadCommentPost(fetchImpl, locks) {
  let requestSequence = 0;
  const storage = new Map();
  const context = {
    fetch: fetchImpl,
    crypto: {randomUUID: () => `comment-request-${++requestSequence}`},
    setTimeout: (callback) => { callback(); return 1; },
    window: {},
    navigator: locks ? {locks} : {},
    localStorage: {
      getItem: (key) => (storage.has(key) ? storage.get(key) : null),
      setItem: (key, value) => { storage.set(key, String(value)); },
      removeItem: (key) => { storage.delete(key); },
    },
    TextEncoder,
  };
  createVmContext(context, ['chat/pending-send.js', 'comment_post.js']);
  return context;
}

function storedSends(context, sessionId) {
  const raw = context.localStorage.getItem('charliebot-pending-send-' + sessionId);
  return raw === null ? null : JSON.parse(raw);
}

// Every scheduled callback has run, so the post has reached its next await.
function settle() {
  return new Promise((resolve) => setImmediate(resolve));
}

// Minimal textarea/old-node double for swapInInlineEditor: records the
// addEventListener registrations so the test can fire keydown and blur.
function editorDom(initialValue) {
  const listeners = {};
  const textarea = {
    value: initialValue,
    addEventListener(name, fn) {
      listeners[name] = fn;
    },
    focus() {},
    select() {},
  };
  const oldNode = {
    parentNode: {
      replaceChild(node, ref) {
        listeners.swapped = node === textarea && ref === oldNode;
      },
    },
  };
  return {
    textarea,
    oldNode,
    listeners,
    fireKey(event) {
      listeners.keydown({...event, preventDefault() {}});
    },
    fireBlur() {
      listeners.blur();
    },
  };
}

test('swapInInlineEditor swaps the node in and treats an empty edit as a cancel', () => {
  const context = loadCommentPost();
  const events = [];
  const finished = [];
  const editor = editorDom('   ');
  context.swapInInlineEditor(editor.textarea, editor.oldNode, (value) => events.push(['commit', value]), () => finished.push(1));

  assert.equal(editor.listeners.swapped, true);
  editor.fireBlur();

  assert.deepEqual(events, [], 'an all-whitespace edit must not commit');
  assert.equal(finished.length, 1, 'cancel still runs finish once');
});

test('swapInInlineEditor commits the raw text then finishes exactly once', () => {
  const context = loadCommentPost();
  const events = [];
  const finished = [];
  const editor = editorDom(' hello ');
  context.swapInInlineEditor(editor.textarea, editor.oldNode, (value) => events.push(['commit', value]), () => finished.push(1));

  editor.fireKey({key: 'Escape'});
  assert.deepEqual(events, [], 'Escape is a cancel: no commit');
  assert.equal(finished.length, 1);

  editor.fireBlur();
  assert.equal(finished.length, 1, 'the done-once flag keeps the second end inert');

  const retry = editorDom(' hello ');
  context.swapInInlineEditor(retry.textarea, retry.oldNode, (value) => events.push(['commit', value]), () => finished.push(1));
  retry.fireKey({key: 'Enter', ctrlKey: true});

  assert.deepEqual(events, [['commit', ' hello ']], 'commit receives the raw text; the tray applies its own trim');
  assert.equal(finished.length, 2);
});

test('postCommentMessage sends the comment-tray request shape', async () => {
  const calls = [];
  const context = loadCommentPost(async (url, options = {}) => {
    calls.push({ url, options });
    return jsonResponse({}, 202);
  });

  await context.postCommentMessage('session 7', 'two lines\nof comment');

  assert.equal(calls.length, 1);
  const call = calls[0];
  assert.equal(call.url, '/api/chat/session%207/message');
  assert.equal(call.options.method, 'POST');
  assert.equal(call.options.credentials, 'same-origin');
  assert.equal(call.options.headers['Content-Type'], 'application/json');
  const body = JSON.parse(call.options.body);
  assert.equal(body.content, 'two lines\nof comment');
  assert.deepEqual(body.uploaded_files, []);
  assert.equal(body.request_id, 'comment-request-1');
});

test('buildClickMessage owns the shared numbered reference and answer format', () => {
  const context = loadCommentPost();
  const message = context.buildClickMessage('[Status · Waiting on you]', [{
    reference: 'Waiting on you · session session-a · item 0123456789abcdef · since 2026-11-06T16:50:57Z',
    answer: 'Done',
  }]);

  assert.equal(message, [
    '[Status · Waiting on you]',
    '',
    '1. ▸ Waiting on you · session session-a · item 0123456789abcdef · since 2026-11-06T16:50:57Z',
    '   ↳ Done',
  ].join('\n'));

  const twoQuestions = context.buildClickMessage('[Status · Waiting on you]', [{
    reference: 'Waiting on you · session session-a · item 0123456789abcdef · since 2026-11-06T16:50:57Z',
    answer: ['Q1 「keep」: keep the file.', 'Q2 「now」: act now.'],
  }]);
  assert.equal(twoQuestions, [
    '[Status · Waiting on you]',
    '',
    '1. ▸ Waiting on you · session session-a · item 0123456789abcdef · since 2026-11-06T16:50:57Z',
    '   ↳ Q1 「keep」: keep the file.',
    '   ↳ Q2 「now」: act now.',
  ].join('\n'));
});

test('postCommentMessage retries a 502, 503 or 504 with one request id, backing off from 1 s', async () => {
  const calls = [];
  const context = loadCommentPost(async (url, options = {}) => {
    calls.push({url, options});
    if (calls.length === 1) throw new TypeError('keepalive refused');
    if (calls.length === 2) return {ok: false, status: 502};
    if (calls.length === 3) return {ok: false, status: 503};
    if (calls.length === 4) return {ok: false, status: 504};
    return jsonResponse({}, 202);
  });
  const delays = [];
  context.setTimeout = (callback, delay) => { delays.push(delay); callback(); return 1; };

  await context.postCommentMessage('s', 'c');

  // Call 1 is refused and call 2 is its immediate plain resend, so the backoff starts after call 2.
  assert.deepEqual(delays, [1000, 2000, 4000]);
  assert.equal(calls.length, 5);
  assert.deepEqual(calls.map((call) => JSON.parse(call.options.body).request_id), [
    'comment-request-1', 'comment-request-1', 'comment-request-1', 'comment-request-1', 'comment-request-1',
  ]);
});

test('postCommentMessage posts with keepalive when the body fits the 64 KiB budget', async () => {
  const calls = [];
  const context = loadCommentPost(async (url, options = {}) => {
    calls.push(options);
    return jsonResponse({}, 202);
  });

  await context.postCommentMessage('s', 'short comment');

  assert.equal(calls.length, 1);
  assert.equal(calls[0].keepalive, true);
});

test('a body of exactly 64 KiB posts with keepalive, and one byte more posts without it', async () => {
  const bodyBytes = (content) => Buffer.byteLength(
    JSON.stringify({content, uploaded_files: [], request_id: 'comment-request-1'}));
  const fits = 'a'.repeat(65536 - bodyBytes(''));
  assert.equal(bodyBytes(fits), 65536);
  const calls = [];
  const context = loadCommentPost(async (url, options = {}) => {
    calls.push(options);
    return jsonResponse({}, 202);
  });

  await context.postCommentMessage('s', fits);
  await context.postCommentMessage('s', fits + 'a');

  assert.deepEqual(calls.map((options) => options.keepalive), [true, false]);
});

test('a multibyte body counts its UTF-8 bytes, so a short-looking body over 64 KiB posts without keepalive', async () => {
  const calls = [];
  const context = loadCommentPost(async (url, options = {}) => {
    calls.push(options);
    return jsonResponse({}, 202);
  });
  // 22000 characters are 66000 UTF-8 bytes: over the budget though the string is short.
  const content = '界'.repeat(22000);

  const result = await context.postCommentMessage('s', content);

  assert.deepEqual(result, {});
  assert.equal(calls.length, 1, 'the over-budget body still sends, once');
  assert.equal(calls[0].keepalive, false);
  assert.equal(JSON.parse(calls[0].body).content, content);
});

test('a network error on a body over 64 KiB waits before its retry', async () => {
  const calls = [];
  const context = loadCommentPost(async (url, options = {}) => {
    calls.push(options);
    if (calls.length === 1) throw new TypeError('offline');
    return jsonResponse({}, 202);
  });
  const delays = [];
  context.setTimeout = (callback, delay) => { delays.push(delay); callback(); return 1; };

  await context.postCommentMessage('s', '界'.repeat(22000));

  assert.deepEqual(delays, [1000]);
  assert.deepEqual(calls.map((options) => JSON.parse(options.body).request_id),
    ['comment-request-1', 'comment-request-1']);
});

test('a keepalive request the browser refuses posts again without keepalive under the same request id', async () => {
  const calls = [];
  const context = loadCommentPost(async (url, options = {}) => {
    calls.push(options);
    if (calls.length === 1) throw new TypeError('keepalive quota exceeded');
    return jsonResponse({}, 202);
  });
  const delays = [];
  context.setTimeout = (callback, delay) => { delays.push(delay); callback(); return 1; };

  const result = await context.postCommentMessage('s', 'c');

  assert.deepEqual(result, {});
  assert.deepEqual(calls.map((options) => options.keepalive), [true, false]);
  assert.deepEqual(calls.map((options) => JSON.parse(options.body).request_id),
    ['comment-request-1', 'comment-request-1']);
  assert.deepEqual(delays, [], 'the plain resend is immediate, not a backoff wait');
});

// A navigator.locks double that logs each send lock's request and release; the sender tab's lock is left out.
function loggingLocks(log) {
  return {
    request: (name, callback) => {
      if (!name.startsWith('charliebot-send-')) return callback();
      log.push('lock ' + name);
      return callback().then(() => log.push('release ' + name));
    },
  };
}

test('the lock is taken, then the text is recorded, then the post goes out, and the answer undoes both', async () => {
  const log = [];
  let answer = null;
  const context = loadCommentPost(() => new Promise((resolve) => {
    log.push('post with ' + JSON.stringify(storedSends(context, 'session 7')));
    answer = resolve;
  }), loggingLocks(log));
  const setItem = context.localStorage.setItem;
  context.localStorage.setItem = (key, value) => { log.push('record'); setItem(key, value); };

  const posted = context.postCommentMessage('session 7', 'c');
  await settle();

  assert.deepEqual(log, ['lock charliebot-send-comment-request-1', 'record',
    'post with [{"request_id":"comment-request-1","content":"c"}]']);
  answer(jsonResponse({}, 202));
  await posted;
  await settle();
  assert.equal(storedSends(context, 'session 7'), null);
  assert.equal(log.at(-1), 'release charliebot-send-comment-request-1');
});

test('a post the server has not answered keeps its record and its lock', async () => {
  const log = [];
  const context = loadCommentPost(async () => ({ok: false, status: 502}), loggingLocks(log));
  context.setTimeout = () => 1;
  context.postCommentMessage('s', 'c');
  await settle();

  assert.deepEqual(storedSends(context, 's'), [{request_id: 'comment-request-1', content: 'c'}]);
  assert.deepEqual(log, ['lock charliebot-send-comment-request-1']);
});

test('a refused post leaves no record and releases its lock', async () => {
  for (const status of [401, 409, 500]) {
    const log = [];
    const context = loadCommentPost(async () => ({ok: false, status}), loggingLocks(log));
    await assert.rejects(context.postCommentMessage('s', 'c'));
    await settle();
    assert.equal(storedSends(context, 's'), null, `HTTP ${status}`);
    assert.equal(log.at(-1), 'release charliebot-send-comment-request-1', `HTTP ${status}`);
  }
});

test('a page without navigator.locks records its post, and no page takes the text back', async () => {
  const context = loadCommentPost(async () => ({ok: false, status: 503}));
  context.setTimeout = () => 1;
  context.postCommentMessage('s', 'c');
  await settle();

  const entries = storedSends(context, 's');
  assert.deepEqual(entries, [{request_id: 'comment-request-1', content: 'c'}]);
  assert.equal((await context.recoverableSendIds('s', entries, () => {})).size, 0);
});

test('a post over a malformed store keeps its raw value under the unreadable key', async () => {
  const context = loadCommentPost(() => new Promise(() => {}));
  context.localStorage.setItem('charliebot-pending-send-s', '[[[not a list');
  context.postCommentMessage('s', 'c');

  assert.equal(context.localStorage.getItem('charliebot-pending-send-unreadable-s'), '[[[not a list',
      'the raw value is set aside before the record overwrites the store');
  assert.deepEqual(storedSends(context, 's'), [{request_id: 'comment-request-1', content: 'c'}]);
});

test('postCommentMessage fails a 500 at once, with one POST and the HTTP message', async () => {
  let attempts = 0;
  const context = loadCommentPost(async () => {
    attempts += 1;
    return {ok: false, status: 500};
  });
  // A scheduled retry throws here, so a regression fails at once instead of looping on immediate timers.
  context.setTimeout = () => { throw new Error('a 500 schedules a retry'); };

  await assert.rejects(context.postCommentMessage('s', 'c'), {message: 'Comment post failed: HTTP 500'});
  assert.equal(attempts, 1);
});

test('postCommentMessage treats a 202 dispatch_error as accepted without retry', async () => {
  let attempts = 0;
  const context = loadCommentPost(async () => {
    attempts += 1;
    return jsonResponse({dispatch_error: 'run already active'}, 202);
  });

  const result = await context.postCommentMessage('s', 'c');

  assert.equal(attempts, 1);
  assert.deepEqual(result, {dispatch_error: 'run already active'});
});

test('postCommentMessage stops on a 4xx and preserves the auth and HTTP messages', async () => {
  const unauthorized = loadCommentPost(async () => ({ ok: false, status: 401 }));
  await assert.rejects(unauthorized.postCommentMessage('s', 'c'), { message: 'log in to comment' });

  let attempts = 0;
  const badRequest = loadCommentPost(async () => {
    attempts += 1;
    return {ok: false, status: 409};
  });
  await assert.rejects(badRequest.postCommentMessage('s', 'c'), {message: 'Comment post failed: HTTP 409'});
  assert.equal(attempts, 1);
});
