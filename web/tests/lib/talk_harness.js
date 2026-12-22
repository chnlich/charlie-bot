// The talk page's test harness, shared by talk_page.test.js (the unit suite) and
// talk_page_noise.integration.test.js: fakes for the task tree, the chat route, the voice endpoint, the microphone
// and the clock, and the helper that feeds microphone chunks through them.
const vm = require('node:vm');

const {readStatic, readPackageStatic} = require('./static_sources');

const CHIEF = 'chief-1';
const TALK_MODULES = [
  'talk-text.js',
  'talk-approval.js',
  'talk-message.js',
  'talk-replies.js',
  'talk-api.js',
  'talk-send.js',
  'talk-live.js',
  'talk-audio.js',
  'talk-sessions.js',
  'talk-controller.js',
];

// The server's table for the English set, as the page receives it (`page_table` in talk/languages.rs).
const TABLE = {
  code: 'en',
  sentences: {voice: 'This is a voice message. It is not a take off.', reply: 'The reply just read is from {name}.'},
  notes: {pending: 'A message is waiting for a yes: {text}', resumed: 'The page was hidden and listens again.'},
  approvalWords: ['起飞', '起飛', '按推荐', '按推薦', 'take off', 'go with the recommended', 'go with the recommendation'],
  yesWords: ['对', '對', 'yes'],
  skipWords: ['跳过', '下一条', 'skip', 'next'],
};

// The server's timestamp for an event `seconds` after the start of the test day.
function stamp(seconds) {
  return new Date(Date.UTC(2026, 11, 16) + seconds * 1000).toISOString();
}

// The start of a notice's English text, before any placeholder. The page's `TALK_SCREEN` is a top-level `const`, which a
// vm context does not expose as a property, so it is read by name from the context's global scope.
function noticeText(h, key) {
  return vm.runInContext('TALK_SCREEN', h.context).notice[key].split('{')[0];
}

// Lets the chained promises of one call finish: each setImmediate drains every microtask queued before it.
async function settle() {
  for (let i = 0; i < 8; i++) await new Promise((resolve) => setImmediate(resolve));
}

function json(body, status = 200) {
  return {ok: status < 400, status, json: async () => body};
}

// The page's scripts in order, in one context. The browser's localStorage is a Map behind the same two methods.
function loadTalkContext() {
  const store = new Map();
  const localStorage = {
    getItem: (key) => (store.has(key) ? store.get(key) : null),
    setItem: (key, value) => store.set(key, String(value)),
    removeItem: (key) => store.delete(key),
  };
  const context = vm.createContext({console, localStorage, URLSearchParams, btoa, atob, TextDecoder});
  vm.runInContext(readStatic('chat/pending-send.js'), context, {filename: 'pending-send.js'});
  for (const name of TALK_MODULES) {
    vm.runInContext(readPackageStatic('features', 'talk', name), context, {filename: name});
  }
  return {context, store};
}

// A fake server. Tree pages hold two rows, so the page must follow each cursor to its end.
function fakeServer() {
  const server = {
    rows: [],
    events: new Map(),
    reads: [],
    liveCreated: [],
    chatCalls: [],
    voiceFailure: null,
    // Session ids whose events route answers an error: id -> the server's detail.
    eventsFailure: new Map(),
    // The detail the read mark answers with while it is set, so the mark fails.
    readFailure: null,
    chatReply: async () => json({}),
    beforeRead: null,
    // When set, the task tree answers only after this promise settles: a read that the start must not wait for.
    treeHold: null,
    // When set, a session has no token and its socket is the server's relay, as on a host with `voice.talk.use_relay`.
    relayMode: false,
  };
  function treePage(url) {
    const parent = url.searchParams.get('parent_id');
    const cursor = Number(url.searchParams.get('cursor') || 0);
    const rows = server.rows.filter((row) => (row.parent || null) === (parent || null));
    const items = rows.slice(cursor, cursor + 2).map((row) => ({
      id: row.id,
      name: row.name,
      task_state: row.task_state,
      has_unread: row.has_unread,
      child_count: server.rows.filter((child) => child.parent === row.id).length,
    }));
    const more = cursor + 2 < rows.length;
    return {items, next_cursor: more ? String(cursor + 2) : null};
  }
  function eventsPage(id, url) {
    const limit = Number(url.searchParams.get('limit'));
    const before = url.searchParams.get('before');
    const list = (server.events.get(id) || []).filter((m) => m.event_index < Number(before));
    const slice = list.slice(Math.max(0, list.length - limit)).map((m) => ({timestamp: stamp(m.event_index), ...m}));
    return {
      messages: slice,
      has_more: list.length > slice.length,
      next_before: slice.length ? slice[0].event_index : null,
    };
  }
  server.fetchFn = async (path, init = {}) => {
    const url = new URL(path, 'http://talk.test');
    const method = init.method || 'GET';
    if (url.pathname === '/api/sessions/tree') {
      if (server.treeHold) await server.treeHold;
      return json(treePage(url));
    }
    const events = url.pathname.match(/^\/api\/sessions\/([^/]+)\/events$/);
    // The route requires `before` on every events request, as the live server does (a 422 names the missing field).
    if (events && !url.searchParams.has('before')) {
      return json({detail: [{type: 'missing', loc: ['query', 'before'], msg: 'Field required'}]}, 422);
    }
    if (events && server.eventsFailure.has(decodeURIComponent(events[1]))) {
      return json({detail: server.eventsFailure.get(decodeURIComponent(events[1]))}, 500);
    }
    if (events) return json(eventsPage(decodeURIComponent(events[1]), url));
    const read = url.pathname.match(/^\/api\/sessions\/([^/]+)\/read$/);
    if (read && method === 'POST') {
      const id = decodeURIComponent(read[1]);
      if (server.readFailure) return json({detail: server.readFailure}, 500);
      server.reads.push(id);
      // A reply that arrives while the mark is on its way is marked read with the rest, as the server does.
      if (server.beforeRead) server.beforeRead(id);
      const row = server.rows.find((r) => r.id === id);
      if (row) row.has_unread = false;
      return json({});
    }
    if (url.pathname === '/api/voice/talk' && method === 'POST') {
      if (server.voiceFailure) return json({error: 'upstream failed'}, server.voiceFailure);
      const n = server.liveCreated.length + 1;
      server.liveCreated.push(JSON.parse(init.body));
      if (server.relayMode) return json({id: `live-${n}`, url: '/ws/talk/relay'});
      return json({id: `live-${n}`, token: `token-${n}`, url: 'wss://live.test/interactions/live'});
    }
    const chat = url.pathname.match(/^\/api\/chat\/([^/]+)\/message$/);
    if (chat && method === 'POST') {
      const body = JSON.parse(init.body);
      server.chatCalls.push({session: decodeURIComponent(chat[1]), body});
      return server.chatReply(body);
    }
    throw new Error(`the fake server has no route for ${method} ${path}`);
  };
  return server;
}

// Model audio with sound in it: 480 samples of a steady tone, as base64 PCM16. Silence is 'AAAA' (three zero bytes).
const SPEECH_CHUNK = Buffer.from(Int16Array.from({length: 480}, (_, i) => (i % 2 ? 3000 : -3000)).buffer).toString('base64');
const SILENT_CHUNK = 'AAAA';

function fakeSocket(url) {
  return {
    url,
    sent: [],
    closed: false,
    onopen: null,
    onmessage: null,
    onclose: null,
    send(frame) {
      this.sent.push(JSON.parse(frame));
    },
    // The close the socket ends with; a close the test names carries its code, as the browser's close event does.
    close(code = 1000) {
      if (this.closed) return;
      this.closed = true;
      if (this.onclose) this.onclose({code});
    },
    open() {
      this.onopen();
    },
    emit(frame) {
      this.onmessage({data: JSON.stringify(frame)});
    },
    // The live socket sends its frames as binary messages; the browser hands each one over as an ArrayBuffer.
    emitBinary(frame) {
      this.onmessage({data: new TextEncoder().encode(JSON.stringify(frame)).buffer});
    },
  };
}

function build({storeItems = {}} = {}) {
  const {context, store} = loadTalkContext();
  for (const [key, value] of Object.entries(storeItems)) store.set(key, value);
  const server = fakeServer();
  const clock = {t: 100000};
  const sockets = [];
  const mic = {
    started: 0,
    stopped: 0,
    onChunk: null,
    async start(onChunk) {
      this.started += 1;
      this.onChunk = onChunk;
    },
    stop() {
      this.stopped += 1;
      this.onChunk = null;
    },
    // One 100 ms chunk of loud or quiet microphone audio.
    feed(loud) {
      this.onChunk(new Float32Array(1600).fill(loud ? 0.5 : 0), 16000);
    },
  };
  const playback = {
    playing: 0,
    stops: 0,
    plays: 0,
    play() {
      this.playing = 1;
      this.plays += 1;
    },
    stop() {
      this.stops += 1;
      this.playing = 0;
    },
    busy() {
      return this.playing > 0;
    },
    // The model's audio has played out.
    finish() {
      this.playing = 0;
    },
  };
  const ui = {
    states: [],
    lines: [],
    notices: [],
    showState(stateText, key) {
      this.states.push(key);
    },
    addLine(label, line) {
      const row = [label, line];
      this.lines.push(row);
      return (next) => {
        row[1] = next;
      };
    },
    // The notice on the screen now, or null when none is shown.
    notice: null,
    showNotice(line) {
      this.notice = line;
      this.notices.push(line);
    },
    hideNotice() {
      this.notice = null;
    },
  };
  const cues = [];
  const wakeLock = {
    acquired: 0,
    released: 0,
    acquire() {
      this.acquired += 1;
    },
    release() {
      this.released += 1;
    },
  };
  const reports = [];
  let seed = 1;
  const controller = context.createTalkController({
    table: TABLE,
    fetchFn: server.fetchFn,
    openSocket: (url) => {
      const socket = fakeSocket(url);
      sockets.push(socket);
      return socket;
    },
    // The page's own helper, so the test runs the URL it builds for the relay.
    relayUrl: (path) => context.talkRelayUrl('https://app.test', path, 'access-key'),
    mic,
    playback,
    cue: (kind) => cues.push(kind),
    ui,
    wakeLock,
    now: () => clock.t,
    // The browser's wall clock, on the same base as the server's test timestamps (see `stamp`).
    wallNow: () => Date.UTC(2026, 11, 16) + clock.t,
    sleep: async (ms) => {
      clock.t += ms;
    },
    random: () => {
      seed = (seed * 16807) % 2147483647;
      return seed / 2147483647;
    },
    report: (error) => reports.push(error),
  });
  return {context, store, server, clock, sockets, mic, playback, ui, cues, wakeLock, reports, controller};
}

// Starts listening for the chief with a tree of `rows`, and connects its live session.
async function started(h, rows = []) {
  h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}, ...rows];
  h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
  await h.controller.start(CHIEF);
  await settle();
  h.sockets[0].open();
  h.sockets[0].emit({event_type: 'interaction.connected', id: 'live-1'});
  await settle();
}

// The start of one utterance, and one frame for each piece of its words.
function speaking(socket, pieces, id = 'u1', source = 'user') {
  socket.emit({event_type: 'output.transcript.start', transcript_id: id, source});
  for (const text of pieces) {
    socket.emit({event_type: 'output.transcript.delta', transcript_id: id, transcription_type: 'final', text});
  }
}

function ended(socket, id = 'u1') {
  socket.emit({event_type: 'output.transcript.stop', transcript_id: id});
}

// A whole utterance of the person: its start, its pieces and its stop.
function utterance(socket, said, id = 'u1') {
  speaking(socket, [said].flat(), id);
  ended(socket, id);
}

function proposal(socket, text, callId = 'c1') {
  socket.emit({event_type: 'function_call', name: 'send_to_chief', arguments: {text}, call_id: callId});
}

function results(socket) {
  return socket.sent.filter((frame) => frame.event_type === 'function_result').map((frame) => frame.result);
}

const CHUNK_SAMPLES = 1600;
const CHUNK_MS = 100;

// Feeds one chunk of microphone audio, lets the page act on it, and answers each connection it opened the way the
// model's socket does. Returns whether the connection was open after the chunk.
async function hear(h, samples) {
  h.clock.t += CHUNK_MS;
  h.mic.onChunk(samples, 16000);
  await settle();
  for (const socket of h.sockets) {
    if (socket.opened || socket.closed) continue;
    socket.opened = true;
    socket.open();
    socket.emit({event_type: 'interaction.connected', id: 'live'});
  }
  await h.controller.tick();
  await settle();
  return h.controller.state().connected;
}

module.exports = {
  CHIEF, TALK_MODULES, TABLE, stamp, noticeText, settle, json, loadTalkContext, fakeServer, SPEECH_CHUNK,
  SILENT_CHUNK, fakeSocket, build, started, speaking, ended, utterance, proposal, results, CHUNK_SAMPLES, CHUNK_MS, hear,
};
