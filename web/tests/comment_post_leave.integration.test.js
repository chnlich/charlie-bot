// ---------------------------------------------------------------------------
// The /diff page's Send when its tab closes right after it (comment_post.js), in a headless Chrome through
// diff_tray_bar.fixture.js. A Send the server holds reaches it once though the tab closes first. A Send the server
// does not take, closed while it retries, stays in the pending-send store under its session, also when the page is too
// busy to run anything as it closes, and an open chat page of the session takes the text without a reload. While the
// sending page stays open, no chat page takes it. A body over 64 KiB still posts while the page is open.
//
// CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome binary. The test fails when it is unset or names no file.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {after, before, test} = require('node:test');

const {until} = require('./session_page_fixture');
const {chatPageState, openChatPage, waitForComposer, waitForHistory} = require('./chat_page.fixture');
const {launchChrome, saveProofScreenshot, stopChrome} = require('./lib/browser_driver');
const {RECORD_POST_KEEPALIVE, readPendingSendRecord} = require('./lib/comment_post_probe');
const {
  SESSION_ID,
  startFixture,
  openDiffPage,
  addCommentOnRow,
} = require('./diff_tray_bar.fixture');

const DESKTOP_SIZE = {width: 1280, height: 900, touch: false};
const posted = [];
let profileDir = null;
let chrome = null;

before(async () => {
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'comment-post-leave-chrome-'));
  chrome = await launchChrome(profileDir, '1280,900');
});
after(() => {
  if (chrome) stopChrome(chrome);
  fs.rmSync(profileDir, {recursive: true, force: true});
});

const settle = () => new Promise((resolve) => setTimeout(resolve, 150));

// Runs in the page: true once the Send button exists and is enabled.
const SEND_ENABLED = '(() => { const send = document.querySelector(".cbdc-send");'
  + ' return Boolean(send) && !send.disabled; })()';

async function openFirstFile(page) {
  await until(() => page.evaluate('document.querySelectorAll(".diff-file-row").length > 0'), 'the file list');
  await page.evaluate('document.querySelector(".diff-file-row").click()');
  await until(() => page.evaluate('document.querySelectorAll("#diff-output .cbdc-line").length > 0'),
    'the first file to render');
}

// Opens the diff, adds one comment on a row and clicks Send.
async function openAndSend(base, text) {
  const {page, targetId} = await openDiffPage(chrome.cdp, base, DESKTOP_SIZE);
  await openFirstFile(page);
  await page.evaluate(RECORD_POST_KEEPALIVE);
  await page.evaluate(`(${addCommentOnRow.toString()})(10, ${JSON.stringify(text)})`);
  await until(() => page.evaluate(SEND_ENABLED), 'Send to be enabled');
  await page.evaluate('document.querySelector(".cbdc-send").click()');
  return {page, targetId};
}

// The session's pending-send record, read from a page of its own on the same origin.
const storedSends = (base) => readPendingSendRecord(chrome.cdp, base, SESSION_ID);

// One fixture per test, so each test's server answers in its own mode.
async function withDiffServer(mode, check) {
  posted.length = 0;
  const postControl = {mode, attempts: 0, held: []};
  const fixture = await startFixture(posted, postControl);
  try {
    await check(fixture.base, postControl);
  } finally {
    fixture.server.close();
  }
}

test('a Send the server holds reaches it once, though its tab closes before the answer', () => withDiffServer('hold',
  async (base, postControl) => {
    const {page, targetId} = await openAndSend(base, 'held note');
    try {
      await until(() => posted.length === 1, 'the POST to reach the server');
      assert.deepEqual(await page.evaluate('window.postKeepalive'), [true], 'the POST asks to outlive the page');
    } catch (error) {
      await chrome.cdp.send('Target.closeTarget', {targetId});
      throw error;
    }
    await chrome.cdp.send('Target.closeTarget', {targetId});
    postControl.held.forEach((answer) => answer());
    await settle();
    assert.equal(posted.length, 1, 'the server takes the message once');
    assert.ok(posted[0].includes('held note'), 'the message carries the comment');
  })
);

test('a Send the server does not take is kept under the session when its tab closes', () => withDiffServer('down',
  async (base, postControl) => {
    const {targetId} = await openAndSend(base, 'down note');
    await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
    await chrome.cdp.send('Target.closeTarget', {targetId});

    const sends = await storedSends(base);
    assert.equal(sends.length, 1, 'the unanswered message is in the store');
    assert.ok(sends[0].content.includes('down note'), 'the record carries the comment');
    assert.equal(typeof sends[0].request_id, 'string');
    assert.equal(posted.length, 0, 'the server took nothing');
  })
);

test('a chat page leaves the text to a sending page that stays open, and the answer leaves no record', () =>
  withDiffServer('down', async (base, postControl) => {
    const {targetId} = await openAndSend(base, 'retrying note');
    let chat = null;
    try {
      await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
      chat = await openChatPage(chrome.cdp, base, SESSION_ID);
      const before = postControl.attempts;
      await until(() => postControl.attempts > before, 'the post to retry while the chat page is open');
      assert.equal((await chatPageState(chat.page, 'retrying note')).composer, '', 'the composer stays empty');
      postControl.mode = 'answer';
      await until(() => posted.length === 1, 'a retry to reach the server');
      await until(async () => await storedSends(base) === null, 'the answered post to leave the store');
      assert.equal((await chatPageState(chat.page, 'retrying note')).composer, '', 'the composer stays empty');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId});
      if (chat) await chrome.cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  })
);

// Keeps the page's main thread busy for `ms` from now on. The short wait lets the busy task start.
async function keepBusy(page, ms) {
  await page.evaluate(`setTimeout(() => { const end = Date.now() + ${ms}; while (Date.now() < end); }, 0); true`);
  await new Promise((resolve) => setTimeout(resolve, 30));
}

// Chrome ends a page that is still busy a few seconds into its close, before the page's pagehide runs.
const BUSY_CLOSE_MS = 4000;

test('a Send from a page that is busy as its tab closes is in the chat composer', () => withDiffServer('down',
  async (base, postControl) => {
    const {page, targetId} = await openAndSend(base, 'busy note');
    await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
    await keepBusy(page, BUSY_CLOSE_MS);
    await chrome.cdp.send('Target.closeTarget', {targetId});

    const chat = await openChatPage(chrome.cdp, base, SESSION_ID);
    try {
      await waitForComposer(chat.page, 'busy note');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  })
);

test('a chat page recovers a sender closed before its storage check', () => withDiffServer('down',
  async (base, postControl) => {
    const chat = await openChatPage(chrome.cdp, base, SESSION_ID);
    try {
      const {targetId} = await openAndSend(base, 'quick close');
      await until(() => postControl.attempts >= 1, 'the first POST');
      await chrome.cdp.send('Target.closeTarget', {targetId});
      await waitForComposer(chat.page, 'quick close');
      assert.equal(await chat.page.evaluate('window.sessionRendered'), 1);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  })
);

test('a chat page open since before the Send shows the text once the sending page is gone', () => withDiffServer('down',
  async (base, postControl) => {
    const chat = await openChatPage(chrome.cdp, base, SESSION_ID);
    try {
      const {targetId} = await openAndSend(base, 'earlier note');
      // A hidden tab's timers run late, so the close waits until the chat page has found the sender still open.
      await until(() => chat.page.evaluate('waitingForSender.size === 1'), 'the chat page to wait for the sender');
      assert.equal((await chatPageState(chat.page, 'earlier note')).composer, '', 'the composer stays empty');
      await chrome.cdp.send('Target.closeTarget', {targetId});
      await waitForComposer(chat.page, 'earlier note');
      assert.equal(await chat.page.evaluate('window.sessionRendered'), 1, 'the page did not render again');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  })
);

test('a chat page opened before the sending page is gone shows its text without a reload', () => withDiffServer('down',
  async (base, postControl) => {
    const {page, targetId} = await openAndSend(base, 'waiting note');
    await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
    const chat = await openChatPage(chrome.cdp, base, SESSION_ID);
    try {
      await keepBusy(page, BUSY_CLOSE_MS);
      await chrome.cdp.send('Target.closeTarget', {targetId});
      await waitForComposer(chat.page, 'waiting note');
      await saveProofScreenshot(chat.page);
      assert.equal(await chat.page.evaluate('window.sessionRendered'), 1, 'the page did not render again');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  })
);

test('a body over 64 KiB posts while the page is open, and leaves no record once answered', () => withDiffServer(
  'answer',
  async (base) => {
    const text = 'x'.repeat(70000);
    const {targetId} = await openAndSend(base, text);
    try {
      await until(() => posted.length === 1, 'the large POST to reach the server');
      assert.ok(Buffer.byteLength(posted[0]) > 65536, 'the body is over the keepalive budget');
      assert.ok(posted[0].includes(text), 'the message carries the whole comment');
      // The server holds the message before the page has its answer, and the page removes the record at the answer.
      await until(async () => await storedSends(base) === null, 'the answered post to leave the store');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId});
    }
  })
);

test('a Send the server does not take is in the chat composer once the tab closes', () => withDiffServer('down',
  async (base, postControl) => {
    const {targetId} = await openAndSend(base, 'down note');
    await until(() => postControl.attempts >= 2, 'the POST to be tried, and its plain resend');
    await chrome.cdp.send('Target.closeTarget', {targetId});

    const chat = await openChatPage(chrome.cdp, base, SESSION_ID);
    try {
      await waitForComposer(chat.page, 'down note');
      const state = await chatPageState(chat.page, 'down note');
      assert.ok(state.composer.includes('down note'), 'the composer holds the unsent text');
      assert.equal(state.inHistory, false, 'the server never took the message, so the history lacks it');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  })
);

test('a Send the server takes after the tab closed is in the chat history, and the composer stays empty', () =>
  withDiffServer('hold', async (base, postControl) => {
    const {targetId} = await openAndSend(base, 'late note');
    await until(() => posted.length === 1, 'the POST to reach the server');
    await chrome.cdp.send('Target.closeTarget', {targetId});
    postControl.held.forEach((answer) => answer());

    const chat = await openChatPage(chrome.cdp, base, SESSION_ID);
    try {
      await waitForHistory(chat.page, 'late note');
      const state = await chatPageState(chat.page, 'late note');
      assert.equal(state.composer, '', 'the composer stays empty');
      assert.equal(state.inHistory, true, 'the history shows the message the server took');
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: chat.targetId});
    }
  })
);

async function withRetryingChat(check) {
  await withDiffServer('down', async (base, control) => {
    const tabs = new Set();
    const open = async () => {
      const {page} = await openChatPage(chrome.cdp, base, SESSION_ID);
      tabs.add(page);
      return page;
    };
    const sender = await open();
    const close = async (page) => {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
      tabs.delete(page);
    };
    try {
      await sender.evaluate(`document.querySelector('#msg-input').value = 'sending'; void sendMessage()`);
      await until(() => control.attempts > 0, 'the first send attempt');
      await check({sender, control, open, close});
    } finally {
      for (const tab of tabs) await close(tab);
    }
  });
}

const composerState = (page) => page.evaluate(`[
  document.querySelector('#msg-input').value, localStorage.getItem(DRAFT_KEY),
  localStorage.getItem('charliebot-pending-send-' + SESSION_ID),
]`);

test('another tab leaves a retrying chat message out of the draft', () => withRetryingChat(
  async ({open, sender, close}) => {
    const reader = await open();
    const [input, draft, pending] = await composerState(reader);
    await saveProofScreenshot(reader);
    assert.equal(input, '');
    assert.equal(draft, null);
    assert.equal(JSON.parse(pending)[0].content, 'sending');

    await close(sender);
    await until(async () => (await composerState(reader))[0] === 'sending', 'the sender lock to release');
    assert.deepEqual(await composerState(reader), ['sending', 'sending', null]);
  }));

test('a closed chat tab leaves its undelivered text for the next open', () => withRetryingChat(
  async ({sender, open, close}) => {
    await close(sender);
    const reader = await open();
    await until(async () => !(await composerState(reader))[2], 'pending send recovery');
    assert.deepEqual(await composerState(reader), ['sending', 'sending', null]);
  }));

test('receipt keeps later typing and clears the pending message across tabs', () => withRetryingChat(
  async ({sender, control, open, close}) => {
    const reader = await open();
    const owner = await sender.evaluate('senderTabLock');
    await sender.evaluate(`document.querySelector('#msg-input').value = 'next'; saveDraftNow()`);
    control.mode = 'answer';
    await until(() => posted.length === 1, 'the retry to arrive');
    await until(async () => !(await composerState(sender))[2], 'the receipt');
    assert.deepEqual(await composerState(sender), ['next', 'next', null]);
    await close(sender);
    // Queue behind the reader's recovery so even a late, erroneous put-back reaches the assertion.
    await reader.evaluate(`navigator.locks.request(${JSON.stringify(owner)}, () => {})`);
    // The sender's draft write can reach the reader after the lock.
    await until(async () => (await composerState(reader))[1] !== null, 'a draft in the reader');
    await saveProofScreenshot(reader);
    assert.deepEqual(await composerState(reader), ['', 'next', null]);
    assert.equal(posted.length, 1);
  }));
