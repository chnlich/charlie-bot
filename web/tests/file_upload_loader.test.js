'use strict';
// File upload loader (web/templates/js/file-upload.js): the document carries this loader in the module's
// place, so the page can paint before the upload code arrives. Until it lands, the work a trigger started
// waits here behind the send gate: a picked file or a pasted image holds the gate while it downloads, so a
// message cannot leave without its attachment, and an input-work window another feature opened holds it
// too. A paste that carries no image neither downloads the module nor loses the paste. These tests hold
// that gate, the download trigger, and the module's own definitions taking over the same names.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const assert = require('node:assert/strict');
const {loadScripts} = require('./lib/static_sources');

const ROOT = path.join(__dirname, '..');
const readLoader = () => fs.readFileSync(path.join(ROOT, 'templates/js/file-upload.js'), 'utf8');
const flush = () => new Promise((resolve) => setImmediate(resolve));

function loadPage() {
  const calls = [];
  const toasts = [];
  const errors = [];
  const uploads = [];
  let resolveLoad = null;
  let rejectLoad = null;
  const attributes = new Set();
  const classes = new Set();
  const button = {
    setAttribute(name) { attributes.add(name); },
    removeAttribute(name) { attributes.delete(name); },
    classList: {
      add(...names) { names.forEach((name) => classes.add(name)); },
      remove(...names) { names.forEach((name) => classes.delete(name)); },
    },
  };
  const listeners = new Map();
  const input = {
    listeners,
    addEventListener(name, listener) { listeners.set(name, listener); },
  };
  const context = {
    document: {
      readyState: 'complete',
      title: '',
      getElementById(id) {
        if (id === 'msg-input') return input;
        if (id === 'send-btn') return button;
        return null;
      },
      createElement: () => ({classList: {add() {}, remove() {}}}),
      addEventListener() {},
    },
    SESSION_ID: 'sess-1',
    SESSION_NAME: 'worker',
    PAGE_HOSTNAME: 'host',
    File,
    FormData: class { append(name, file) { this.file = file; } },
    fetch: (url, options) => {
      uploads.push(options.body.file);
      return new Promise(() => {});
    },
    loadPageStyles(key, paths) {
      return Promise.resolve();
    },
    loadPageScripts(key, paths) {
      calls.push({key, paths});
      return new Promise((resolve, reject) => {
        resolveLoad = resolve;
        rejectLoad = reject;
      });
    },
    console: {error: (message) => errors.push(message), warn() {}},
    showToast: (message, warning) => toasts.push({message, warning}),
  };
  const pageEvents = new Map();
  context.document.addEventListener = (name, listener) => pageEvents.set(name, listener);
  context.window = {addEventListener: (name, listener) => pageEvents.set(name, listener)};
  // The retry waits run only when a test fires them.
  const timers = [];
  context.setTimeout = (run, delay) => timers.push({run, delay});
  context.clearTimeout = (id) => { if (id) timers[id - 1].run = () => {}; };
  context.globalThis = context;
  vm.createContext(context);
  vm.runInContext(readLoader(), context, {filename: 'templates/js/file-upload.js'});
  // The module reads the session the page displays; the page has that module before the upload one.
  const land = () => {
    loadScripts(context, ['chat/displayed-session.js', 'file-upload.js']);
  };
  return {
    context, calls, toasts, errors, uploads, input, attributes, classes, land, timers, pageEvents,
    resolveLoad: () => resolveLoad(),
    rejectLoad: (error) => rejectLoad(error),
  };
}

// Dispatches an image paste as a browser does: the clipboard data is readable while the listener runs and empty after.
function pasteImages(rig, files) {
  let live = true;
  const items = files.map((file) => ({kind: 'file', type: file.type, getAsFile: () => (live ? file : null)}));
  const event = pasteEvent(items);
  rig.input.listeners.get('paste')(event);
  live = false;
  items.length = 0;
  return event;
}

const png = (content) => new File([content], 'image.png', {type: 'image/png'});
const contents = (files) => Promise.all(files.map((file) => file.text()));

// The download settles: the module is evaluated, then the loader's promise resolves.
async function landModule(rig) {
  await flush();
  rig.land();
  rig.resolveLoad();
  await flush();
}

function pasteEvent(items) {
  const event = {
    prevented: false,
    preventDefault() { this.prevented = true; },
    clipboardData: {items},
  };
  return event;
}

test('the first attachment action starts the module download', async () => {
  const rig = loadPage();
  assert.deepEqual(Array.from(rig.calls), [], 'the document loads no upload code');
  rig.context.handleFiles({files: []});
  await flush();
  assert.equal(rig.calls.length, 1);
  assert.equal(rig.calls[0].key, 'file-upload');
  assert.equal(rig.calls[0].paths.length, 1);
  assert.equal(rig.calls[0].paths[0], '/static/js/file-upload.js');
});

test('before the module lands the gate reads no attachment and no upload in flight', () => {
  const rig = loadPage();
  assert.equal(rig.context.blockIfUploadsInFlight(), false);
  assert.deepEqual(Array.from(rig.context.getUploadedFilesForPayload()), []);
  assert.deepEqual(Array.from(rig.context.toPayloadFiles([{filename: 'a.txt'}])), []);
  assert.equal(rig.context.handleFiles({files: []}), undefined);
  assert.equal(rig.context.renderFileChips(), undefined);
  assert.deepEqual(Array.from(rig.toasts), []);
  assert.equal(typeof rig.input.listeners.get('paste'), 'function', 'a screenshot pasted before the module lands is kept');
});

test('a picked file holds the send gate until the module lands and its upload starts', async () => {
  const rig = loadPage();
  rig.context.handleFiles({files: [{name: 'a.txt'}]});
  assert.equal(rig.context.blockIfUploadsInFlight(), true, 'the message waits for the file it carries');
  assert.match(rig.toasts[0].message, /attachment upload/);
  assert.equal(rig.attributes.has('disabled'), true, 'the send button shows the wait');

  await flush();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.equal(rig.context.blockIfUploadsInFlight(), true, 'the module\'s own upload window holds the gate now');
  assert.equal(rig.attributes.has('disabled'), true);
});

test('an input-work window holds the gate from before the module lands, and a settle before it cancels the start', async () => {
  const rig = loadPage();
  rig.context.inputWorkStarted('Transcribing the recording');
  assert.equal(rig.context.blockIfUploadsInFlight(), true);
  assert.equal(rig.toasts[0].message, 'Transcribing the recording');
  rig.context.inputWorkSettled('Transcribing the recording');
  assert.equal(rig.context.blockIfUploadsInFlight(), false);

  await flush();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.equal(rig.context.blockIfUploadsInFlight(), false, 'the settled window forwards no open start');
});

test('an input-work window still open when the module lands moves into the module', async () => {
  const rig = loadPage();
  rig.context.inputWorkStarted('Transcribing the recording');
  await flush();
  rig.land();
  rig.resolveLoad();
  await flush();
  assert.equal(rig.context.blockIfUploadsInFlight(), true, 'the module holds the window the loader opened');
  rig.context.inputWorkSettled('Transcribing the recording');
  assert.equal(rig.context.blockIfUploadsInFlight(), false);
});

test('a plain-text paste neither downloads the module nor cancels the paste', () => {
  const rig = loadPage();
  const event = pasteEvent([{kind: 'string', type: 'text/plain'}]);
  rig.input.listeners.get('paste')(event);
  assert.equal(event.prevented, false, 'the text paste keeps its default action');
  assert.deepEqual(Array.from(rig.calls), [], 'text alone is no attachment action');
});

test('an image paste cancels the paste and starts the download while it travels', async () => {
  const rig = loadPage();
  const event = pasteEvent([{kind: 'file', type: 'image/png', getAsFile: () => ({})}]);
  rig.input.listeners.get('paste')(event);
  assert.equal(event.prevented, true, 'the cancel runs while the event dispatches');
  await flush();
  assert.equal(rig.calls.length, 1);
  assert.equal(rig.context.blockIfUploadsInFlight(), true, 'the screenshot waits behind the gate');
});

test('a download the server did not answer keeps the file, the gate and the retry', async () => {
  const rig = loadPage();
  pasteImages(rig, [png('kept')]);
  await flush();
  for (let attempt = 0; attempt < 7; attempt += 1) {
    rig.rejectLoad(new Error('offline'));
    await flush();
    rig.timers.at(-1).run();
    await flush();
  }
  assert.equal(rig.context.blockIfUploadsInFlight(), true, 'the message still waits for its attachment');
  assert.match(rig.toasts.at(-1).message, /waiting for the connection/);
  assert.equal(rig.context.heldAttachmentCount(), 1, 'an update would lose it');
  assert.ok(Math.max(...rig.timers.map((timer) => timer.delay)) <= 30000);
  await landModule(rig);
  assert.deepEqual(await contents(rig.uploads), ['kept']);
});

test('a refused script keeps the file held and lets text be sent', async () => {
  const rig = loadPage();
  rig.context.handleFiles({files: [new File(['a'], 'a.txt')]});
  await flush();
  rig.rejectLoad(Object.assign(new Error('another release'), {scriptRefused: true}));
  await flush();
  assert.equal(rig.context.blockIfUploadsInFlight(), false);
  assert.equal(rig.context.heldAttachmentCount(), 1);
  rig.pageEvents.get('online')();
  await landModule(rig);
  assert.deepEqual(await contents(rig.uploads), ['a']);
});

test('pastes made across failed downloads attach together, each once and in order', async () => {
  const rig = loadPage();
  pasteImages(rig, [png('first')]);
  await flush();
  rig.rejectLoad(new Error('offline'));
  await flush();
  pasteImages(rig, [png('second')]);
  await flush();
  assert.equal(rig.calls.length, 2, 'attaching something else tries again at once');
  await landModule(rig);
  rig.pageEvents.get('charliebot:client-socket-open')();
  assert.deepEqual(await contents(rig.uploads), ['first', 'second']);
});

test('a held file attaches only in the session it was attached to', async () => {
  const rig = loadPage();
  pasteImages(rig, [png('mine')]);
  await flush();
  rig.context.SESSION_ID = 'sess-2';
  assert.equal(rig.context.blockIfUploadsInFlight(), false, 'the other session is free to send');
  await landModule(rig);
  assert.deepEqual(await contents(rig.uploads), []);
  rig.context.SESSION_ID = 'sess-1';
  rig.context.setDisplayedSession('sess-1', 'worker');
  rig.pageEvents.get('charliebot:session-data-load')?.();
  assert.deepEqual(await contents(rig.uploads), ['mine']);
});

test('the module defines the same names when it lands', () => {
  const rig = loadPage();
  rig.land();
  const file = {id: 1, filename: 'a.txt', path: '/tmp/a.txt', size: 2, status: 'uploaded'};
  assert.equal(
    JSON.stringify(Array.from(rig.context.toPayloadFiles([file]))),
    JSON.stringify([{filename: 'a.txt', path: '/tmp/a.txt', size: 2}]),
    'the wire projection is the module\'s, not the loader\'s empty answer',
  );
  rig.context.inputWorkStarted('busy');
  assert.equal(rig.context.blockIfUploadsInFlight(), true, 'an input-work window now holds the send gate');
  rig.context.inputWorkSettled('busy');
  assert.equal(rig.context.blockIfUploadsInFlight(), false);
});

test('an image pasted before the module lands is uploaded', async () => {
  const rig = loadPage();
  pasteImages(rig, [png('first')]);
  await landModule(rig);
  assert.deepEqual(await contents(rig.uploads), ['first']);
  assert.match(rig.uploads[0].name, /^screenshot-\d{8}-\d{6}\.png$/);
});

test('each pick made before the module lands is uploaded once', async () => {
  const rig = loadPage();
  const picker = {files: [new File(['a'], 'a.txt')], value: 'a.txt'};
  rig.context.handleFiles(picker);
  picker.files = [new File(['b'], 'b.txt')];
  rig.context.handleFiles(picker);
  await landModule(rig);
  assert.deepEqual(await contents(rig.uploads), ['a', 'b']);
  assert.equal(picker.value, '', 'the same file can be picked again');
});

test('pastes and picks made before the module lands attach in order under distinct names', async () => {
  const rig = loadPage();
  pasteImages(rig, [png('first')]);
  rig.context.handleFiles({files: [new File(['picked'], 'a.txt')]});
  pasteImages(rig, [png('second')]);
  await landModule(rig);
  assert.deepEqual(await contents(rig.uploads), ['first', 'picked', 'second']);
  // The upload route overwrites a file of the same name.
  assert.equal(new Set(rig.uploads.map((file) => file.name)).size, 3);
});

test('a failed download with no file waiting shows no toast', async () => {
  const rig = loadPage();
  rig.context.inputWorkStarted('Transcribing the recording');
  await flush();
  rig.rejectLoad(new Error('offline'));
  await flush();
  assert.deepEqual(Array.from(rig.toasts), []);
});
