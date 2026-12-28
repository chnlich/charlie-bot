// ---------------------------------------------------------------------------
// The browser-side fakes the talk tab harnesses inject before the page's own scripts run: a voice endpoint that
// answers the token request, a live socket the harness answers frame by frame on the fake.invalid URL only, a
// silent microphone, the trial talk's front, the task tree and the events of the sessions the test holds, and the chat route's send. The
// page's code is the real code; only the voice network, the voice socket and the microphone are fake — the session
// page's own socket and fetches run for real. The harness reads `window.__fake` and drives `window.__emit`.
// ---------------------------------------------------------------------------
const {userName} = require('./host-config.js');

module.exports = `
(() => {
  // The target opens on about:blank first, which has no media devices; the fakes apply to the talk page's document.
  if (!location.href.startsWith('http')) return;
  const state = window.__fake = {
    socket: null, sockets: 0, sent: [], spoken: [], micGain: null, chat: [], tokens: 0, tokenFails: 0, lastTalkBody: null, reads: [], sessions: [],
    micPermission: 'granted', micBlocked: false, micStreams: [], chatDown: false, pageSession: null,
    // The trial's front: it answers each utterance delayMs after its end mark with answerMs of audio in 200 ms
    // parts, so a noise can land inside the answer. It tells words from a bare noise by the audio's zero crossings:
    // the harness's speech is a tone near 900 a second, a noise burst thousands. Words that follow a pause
    // interrupt the answer in flight about a quarter second after the activity starts, and their transcription
    // follows the end mark; a noise gets neither, and the answer plays on whole. It also speaks a result it is
    // handed. The first message about an ended utterance goes out firstMs after its end mark, and an activity
    // start that lands before it is lost, as the real service's is. The trial's look: a test sets news to
    // {item, sentence}, and the next look hands the item to the trial session, whose turn ends with the
    // sentence. A number in echoDb plays the front's audio into the microphone too, this many dB below the level
    // the speaker plays it at (talkPlayedRms).
    // playedAt holds when the page started each block of front audio, and parts how many answer parts it sent.
    trialOpens: 0, looks: 0, news: null, micContext: null,
    front: {delayMs: 500, answerMs: 1000, firstMs: 100, echoDb: null, utterances: 0, parts: 0},
    playedAt: [],
  };
  const sourceStart = AudioBufferSourceNode.prototype.start;
  AudioBufferSourceNode.prototype.start = function (...args) {
    if (!this.__echo && !this.__mic) {
      state.playedAt.push(performance.now());
      if (state.front.echoDb !== null) echo(this.buffer);
    }
    return sourceStart.apply(this, args);
  };

  // 24 kHz PCM16 of a square tone at about the level of speech, as base64.
  const frontPcm = (ms) => {
    const bytes = new Uint8Array(new Int16Array(24 * ms).map((_, i) => (i % 100 < 50 ? 3000 : -3000)).buffer);
    let binary = '';
    for (const byte of bytes) binary += String.fromCharCode(byte);
    return btoa(binary);
  };

  // What the speaker plays reaches the microphone too, state.front.echoDb down. The argument is the front's audio before
  // the page makes it louder.
  function echo(played) {
    const context = state.micContext;
    const buffer = context.createBuffer(1, played.length, played.sampleRate);
    buffer.copyToChannel(played.getChannelData(0), 0);
    const source = context.createBufferSource();
    source.__echo = true;
    source.buffer = buffer;
    const gain = context.createGain();
    const samples = played.getChannelData(0);
    const rms = Math.sqrt(samples.reduce((sum, v) => sum + v * v, 0) / samples.length);
    gain.gain.value = 10 ** (state.front.echoDb / 20) * talkPlayedRms(rms) / rms;
    source.connect(gain).connect(state.micDestination);
    source.start();
  }

  // The loud part of one audio frame as zero crossings per second and its level: the harness's tone crosses near
  // 900 a second, a noise burst thousands, and a low rumble hundreds.
  function crossingsOf(data) {
    const bytes = Uint8Array.from(atob(data), (c) => c.charCodeAt(0));
    const view = new DataView(bytes.buffer);
    let crossings = 0;
    let sum = 0;
    let prev = 0;
    for (let i = 0; i + 1 < bytes.length; i += 2) {
      const v = view.getInt16(i, true);
      sum += v * v;
      if (v !== 0 && prev !== 0 && (v < 0) !== (prev < 0)) crossings += 1;
      prev = v;
    }
    const samples = bytes.length / 2;
    return {crossings, seconds: samples / 16000, rms: Math.sqrt(sum / samples) / 32768};
  }

  // The front's verdict on the activity in flight. Words interrupt an answer in flight; a noise changes nothing.
  // Words settle early so the interruption lands while the person still speaks; a noise is judged at the end
  // mark, on all the audio the activity carried — a thin slice of it can still be an edge of speech.
  function judge(socket, turn, final) {
    if (turn.judged) return;
    const rate = turn.seconds > 0 ? turn.crossings / turn.seconds : 0;
    if (!final && !(rate > 250 && rate < 3000)) {
      turn.timer = setTimeout(() => { if (socket.turn === turn) judge(socket, turn, false); }, 60);
      return;
    }
    turn.judged = true;
    turn.words = rate > 250 && rate < 3000;
    if (!turn.words || !socket.answering) return;
    clearTimeout(socket.answering);
    socket.answering = null;
    socket.emit({serverContent: {interrupted: true}});
    socket.emit({serverContent: {turnComplete: true}});
  }

  // The answer to a finished utterance: its transcription firstMs after the end mark — the first message about
  // the ended speech — answerMs of audio in 200 ms parts, then its words and the turn's end.
  function answer(socket) {
    const n = ++state.front.utterances;
    socket.pendingFirst = setTimeout(() => {
      socket.pendingFirst = null;
      socket.emit({serverContent: {inputTranscription: {text: 'part' + n + ' '}}});
    }, state.front.firstMs);
    const parts = Math.max(1, Math.round(state.front.answerMs / 200));
    let sent = 0;
    const step = () => {
      if (sent === parts) {
        socket.answering = null;
        socket.emit({serverContent: {outputTranscription: {text: 'answer' + n}}});
        socket.emit({serverContent: {turnComplete: true}});
        return;
      }
      state.front.parts += 1;
      socket.emit({serverContent: {modelTurn: {parts: [{inlineData: {data: frontPcm(200)}}]}}});
      sent += 1;
      socket.answering = setTimeout(step, 200);
    };
    socket.answering = setTimeout(step, state.front.delayMs);
  }

  // One frame the page sent to the trial's front.
  function frontTakes(socket, frame) {
    const input = frame.realtimeInput;
    if (frame.setup) setTimeout(() => socket.emit({setupComplete: {}}), 20);
    if (input?.activityStart) {
      // A start before the service's first message about the ended speech is lost: its turn is never judged.
      const lost = Boolean(socket.pendingFirst);
      const turn = socket.turn = {crossings: 0, seconds: 0, judged: lost, timer: null};
      turn.timer = setTimeout(() => { if (socket.turn === turn) judge(socket, turn, false); }, 240);
    }
    if (input?.text) {
      socket.emit({serverContent: {modelTurn: {parts: [{inlineData: {data: frontPcm(state.front.answerMs)}}]}}});
      socket.emit({serverContent: {outputTranscription: {text: input.text.replace(/\\[回音\\](（[^）]*）| )?/g, '')}}});
      socket.emit({serverContent: {turnComplete: true}});
    }
    if (input?.audio?.data && socket.turn && !socket.turn.judged) {
      const stat = crossingsOf(input.audio.data);
      if (stat.rms >= 0.02) {
        socket.turn.crossings += stat.crossings;
        socket.turn.seconds += stat.seconds;
      }
    }
    if (input?.activityEnd && socket.turn) {
      const turn = socket.turn;
      socket.turn = null;
      clearTimeout(turn.timer);
      judge(socket, turn, true);
      if (turn.words) answer(socket);
    }
  }

  const json = (body, status = 200) =>
    new Response(JSON.stringify(body), {status, headers: {'Content-Type': 'application/json'}});
  const realFetch = window.fetch.bind(window);

  window.fetch = async (path, init = {}) => {
    const url = new URL(String(path), location.href);
    const method = (init.method || 'GET').toUpperCase();
    if (url.pathname === '/api/voice/talk') {
      state.tokens += 1;
      state.lastTalkBody = JSON.parse(init.body);
      if (state.tokenFails > 0) {
        state.tokenFails -= 1;
        return json({detail: 'synthetic token failure'}, 503);
      }
      return json({id: 'synthetic-interaction-' + state.tokens, url: 'wss://fake.invalid/live', token: 'synthetic-token'});
    }
    if (url.pathname === '/api/voice/talk/trial') {
      state.trialOpens += 1;
      return json({url: '/fake.invalid/trial', setup: {setup: {}}, user_name: ${JSON.stringify(userName())}});
    }
    if (url.pathname === '/api/voice/talk/trial/look') {
      state.looks += 1;
      if (state.news) {
        const s = state.sessions.find((x) => x.id === state.news.session);
        for (const [role, content] of [['agent_message', state.news.item], ['assistant', state.news.sentence],
          ['separator', '']]) {
          s.messages.push({role, content, event_index: s.messages.length});
        }
        state.news = null;
      }
      return json({waiting: [], handed: []});
    }
    if (url.pathname === '/api/voice/talk/speak') {
      state.spoken.push(JSON.parse(init.body).text);
      // Half a second of audible 24 kHz PCM16: a square wave.
      const samples = new Int16Array(12000);
      for (let i = 0; i < samples.length; i++) samples[i] = i % 100 < 50 ? 3000 : -3000;
      return new Response(samples.buffer, {status: 200});
    }
    if (url.pathname === '/api/sessions/tree') {
      const items = state.sessions.map((s) => ({
        id: s.id, name: s.name, task_state: 'open', has_unread: s.unread, child_count: 0,
      }));
      return json({items, next_cursor: null});
    }
    const events = url.pathname.match(/^\\/api\\/sessions\\/([^/]+)\\/events$/);
    if (events) {
      const s = state.sessions.find((x) => x.id === decodeURIComponent(events[1]));
      // A session the page itself has open is real; its reads pass through to the server.
      if (!s) return realFetch(path, init);
      if (state.eventsFail === s.id) return json({detail: 'synthetic read failure'}, 500);
      const limit = Number(url.searchParams.get('limit') || 40);
      const before = url.searchParams.get('before');
      if (before === null) return json({detail: [{type: 'missing', loc: ['query', 'before'], msg: 'Field required'}]}, 422);
      const all = s.messages.filter((m) => m.event_index < Number(before));
      const page = all.slice(-limit);
      return json({messages: page, has_more: page.length < all.length, next_before: page.length ? page[0].event_index : 0});
    }
    const read = url.pathname.match(/^\\/api\\/sessions\\/([^/]+)\\/read$/);
    if (read && method === 'POST') {
      const s = state.sessions.find((x) => x.id === decodeURIComponent(read[1]));
      if (!s) return realFetch(path, init);
      s.unread = false;
      // The session page marks its own open session read; the harness's reads list counts the talk's marks only.
      if (s.id !== state.pageSession) state.reads.push(s.id);
      return json({ok: true});
    }
    const chat = url.pathname.match(/^\\/api\\/chat\\/([^/]+)\\/message$/);
    if (chat && method === 'POST') {
      if (state.chatDown) throw new TypeError('synthetic network failure');
      const body = JSON.parse(init.body);
      state.chat.push({session: decodeURIComponent(chat[1]), body});
      // As the server and the back do: the talk's lines show in the session, and their turn ends with a dash.
      const talked = body.input_mode === 'talk' && state.sessions.find((x) => x.id === decodeURIComponent(chat[1]));
      if (talked) {
        for (const message of [{role: 'user', ...body}, {role: 'assistant', content: '-'}, {role: 'separator'}]) {
          talked.messages.push({...message, event_index: talked.messages.length});
        }
      }
      return json({ok: true, event_index: 99});
    }
    return realFetch(path, init);
  };

  // The session page keeps its own socket: only the voice relay's fake.invalid URL is faked, every other socket is
  // the real one. A constructor that returns an object yields that object, so the real socket serves untouched.
  const NativeWS = window.WebSocket;
  class FakeSocket {
    constructor(url, protocols) {
      if (!String(url).includes('fake.invalid')) return new NativeWS(url, protocols);
      this.url = url;
      this.readyState = 0;
      this.frames = [];
      state.sockets += 1;
      state.socket = this;
      setTimeout(() => {
        if (this.readyState !== 0) return;
        this.readyState = 1;
        if (this.onopen) this.onopen({});
      }, 5);
    }
    send(data) {
      const frame = JSON.parse(data);
      this.frames.push(frame);
      state.sent.push(frame);
      if (this.url.includes('fake.invalid/trial')) frontTakes(this, frame);
    }
    close() {
      if (this.readyState === 3) return;
      this.readyState = 3;
      if (this.turn) clearTimeout(this.turn.timer);
      if (this.answering) clearTimeout(this.answering);
      if (this.pendingFirst) clearTimeout(this.pendingFirst);
      setTimeout(() => { if (this.onclose) this.onclose({}); }, 0);
    }
    // The live socket sends binary messages; with binaryType 'arraybuffer' the page gets each frame as an ArrayBuffer.
    emit(frame) {
      if (!this.onmessage) return;
      const text = JSON.stringify(frame);
      this.onmessage({data: this.binaryType === 'arraybuffer' ? new TextEncoder().encode(text).buffer : text});
    }
  }
  window.WebSocket = FakeSocket;
  // The person speaks: the microphone is loud for a moment, then quiet long enough for the page to hear the speech end.
  window.__voice = async () => {
    if (!state.micGain) return;
    state.micGain.value = 0.5;
    await new Promise((resolve) => setTimeout(resolve, 400));
    state.micGain.value = 0;
    await new Promise((resolve) => setTimeout(resolve, 1000));
  };
  // A burst of noise into the microphone for ms, as a bump or a horn would sound: loud, and nothing like the
  // tone the harness's speech is.
  window.__noise = (ms) => {
    const context = state.micContext;
    const length = Math.round(context.sampleRate * ms / 1000);
    const buffer = context.createBuffer(1, length, context.sampleRate);
    const data = buffer.getChannelData(0);
    let seed = 1234567;
    for (let i = 0; i < length; i++) {
      seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
      data[i] = (seed / 0x7fffffff - 0.5) * 0.9;
    }
    const source = context.createBufferSource();
    source.__mic = true;
    source.buffer = buffer;
    source.connect(state.micDestination);
    source.start();
  };
  window.__emit = (frame) => state.socket.emit(frame);

  navigator.permissions.query = async () => ({state: state.micPermission});
  navigator.mediaDevices.getUserMedia = async () => {
    if (state.micBlocked) throw new DOMException('the synthetic microphone is blocked', 'NotAllowedError');
    const context = new AudioContext();
    const destination = context.createMediaStreamDestination();
    const oscillator = context.createOscillator();
    const gain = context.createGain();
    gain.gain.value = 0;
    oscillator.connect(gain).connect(destination);
    oscillator.start();
    state.micGain = gain.gain;
    state.micContext = context;
    state.micDestination = destination;
    state.micStreams.push(destination.stream);
    return destination.stream;
  };
})();
`;
