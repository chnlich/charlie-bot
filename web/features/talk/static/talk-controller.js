// The talk page's controller: the live connection, the reply reader and the send to the chief. It has no DOM. The page
// hands it the browser's parts (fetch, socket, microphone, speaker, cue sounds, screen, wake lock, clock), so the
// browser tests run it with fakes. The model proposes a text through its call; the page decides whether it is sent.

// Quiet seconds before the socket closes; the page then listens without a connection.
const TALK_QUIET_MS = 8000;
// How often the page asks the task tree for sessions with unread replies, counted from the start of each poll.
const TALK_POLL_MS = 1000;
// Quiet milliseconds the user leaves before a queued reply is read.
const TALK_USER_IDLE_MS = 1200;
// Model silence, after its audio, that counts as the end of its reading of a reply.
const TALK_READ_QUIET_MS = 1500;
// A reading that makes no audio within this time is skipped, and its session stays unread.
const TALK_READ_START_MS = 15000;
// A socket with no `interaction.connected` within this time counts as dropped. A healthy answer takes under a second;
// this leaves a slow phone network over ten times that, and each further failure waits longer before the next try.
const TALK_CONNECT_MS = 10000;
// The tool the model calls to propose a text to the chief.
const TALK_SEND_TOOL = 'send_to_chief';
// The close code the gateway sends when its pod moves. The page reconnects without a notice.
const TALK_RESTART_CODE = 1012;
const TALK_CONTEXT_LINES = 8;
const TALK_CONTEXT_CHARS = 2000;

// The text of a notice with its {name} and {reason} parts filled in.
function talkFormat(template, args) {
  return template.replace(/\{(\w+)\}/g, (match, key) => (key in args ? String(args[key]) : match));
}

// Builds a controller. `deps`: table (the server's words and sentences for the language), fetchFn, openSocket(url), mic,
// playback, cue(kind), ui, wakeLock, now(), sleep(ms), random(), report(error), relayUrl(path) (the socket URL of the
// server's relay, for a session that has no token). `ui` takes showState(text, key),
// addLine(role, text), showNotice(text), hideNotice(). The screen text is TALK_SCREEN (talk-text.js), English in every language.
function createTalkController(deps) {
  const text = TALK_SCREEN;
  const table = deps.table;
  const book = createReplyBook();
  const detector = talkSpeechDetector();
  const preBuffer = talkPreBuffer();
  const names = new Map();
  const notes = [];
  const lines = [];
  let mode = 'idle';
  let chief = null;
  let conn = null;
  // The text the page said back last, waiting for a yes. It lives only as long as its connection, and any other speech ends it.
  let proposal = null;
  // Whether pause dropped a waiting proposal. Resume says so, since a sound or a line while hidden
  // would not reach the person.
  let unsentWhileHidden = false;
  // The reply that the latest speech cut off, which a skip word may still leave unread.
  let lastCut = null;
  let lastSpeechAt = -Infinity;
  let lastReadName = null;
  let openAttempt = 0;
  // The browser's wall clock when listening started: a session first seen later takes its replies from here on.
  let startedAtMs = 0;
  let nextOpenAt = 0;
  let nextPollAt = 0;
  let polling = false;
  // The sessions whose last read failed, each with its notice line. The notice names them until each one's next good read.
  const failed = new Map();
  // The failure notice's text while it is the page's notice; a notice of another kind is never cleared by it.
  let failureLine = null;
  // The notice the page shows now, whatever raised it.
  let shownNotice = null;
  // Sessions whose spoken reply was not marked read: the next poll marks them again.
  const markPending = new Set();

  function showState(key, args) {
    deps.ui.showState(talkFormat(text.state[key], args || {}), key);
  }

  function showLine(line) {
    deps.ui.showNotice(line);
    shownNotice = line;
    return line;
  }

  function notify(key, args, sound) {
    if (sound) deps.cue(sound);
    return showLine(talkFormat(text.notice[key], args || {}));
  }

  // Clears the waiting proposal, if one waits, and reports whether one did. A caller that raises its own notice for the
  // drop carries the not-sent sentence in that notice (see unsentSentence).
  function dropProposal() {
    const waiting = proposal !== null;
    proposal = null;
    return waiting;
  }

  // A waiting proposal that can no longer be sent: the label goes, and the page says on the screen that the words were
  // not sent, with one sound. The state it shows is the page's mode, which holds no proposal.
  function endProposal() {
    if (!dropProposal()) return;
    showState(mode);
    notify('notSent', {}, 'notice');
  }

  // The not-sent sentence that a notice of a dropped connection or of a resume adds, or nothing when
  // no proposal waited.
  function unsentSentence(dropped) {
    return dropped ? `${text.notice.notSent} ` : '';
  }

  // A failed read of one session. The notice names the session and the cause; the session is read again on the next
  // poll, and the other sessions are read meanwhile.
  function failSession(sessionId, name, error) {
    reportError(error);
    if (!failed.has(sessionId)) deps.cue('notice');
    failed.set(sessionId, talkFormat(text.notice.sessionFailed, {name, reason: error.message}));
    showFailures();
  }

  // A good read of a session: its notice goes once no session is failing.
  function passSession(sessionId) {
    if (failed.delete(sessionId)) showFailures();
  }

  function showFailures() {
    if (failed.size) {
      failureLine = showLine([...failed.values()].join(' '));
      return;
    }
    if (failureLine !== null && shownNotice === failureLine) {
      deps.ui.hideNotice();
      shownNotice = null;
    }
    failureLine = null;
  }

  // A failing session that the tree no longer lists as open has no read to wait for, so its notice goes with it.
  function forgetClosed(rows) {
    const before = failed.size;
    for (const sessionId of failed.keys()) {
      if (!rows.some((row) => row.id === sessionId)) failed.delete(sessionId);
    }
    if (failed.size !== before) showFailures();
  }

  // One line of the talk log under its label, which the page shows and the next connection's context carries. Returns
  // a function that replaces the line's words in both.
  function addLine(label, line) {
    const rewrite = deps.ui.addLine(label, line);
    const entry = {label, line};
    lines.push(entry);
    if (lines.length > TALK_CONTEXT_LINES * 4) lines.splice(0, lines.length - TALK_CONTEXT_LINES * 4);
    return (next) => {
      entry.line = next;
      rewrite(next);
    };
  }

  // The context the next connection carries: the newest lines of the talk, and the notes the page has for the model.
  function contextText() {
    const recent = lines.slice(-TALK_CONTEXT_LINES).map((entry) => `${entry.label}: ${entry.line}`).join('\n');
    const joined = [...notes, recent].filter(Boolean).join('\n');
    return joined.slice(-TALK_CONTEXT_CHARS);
  }

  function reportError(error) {
    deps.report(error);
  }

  // A session is marked read only when each of its new replies was spoken. The mark clears the server's unread flag for
  // every reply, so the events are read once more after it: a reply that arrived in between is spoken, not marked unheard.
  async function markReadIfDone(sessionId) {
    if (book.hasQueued(sessionId) || book.hasLeft(sessionId)) return;
    const messages = await talkMessagesAfter(deps.fetchFn, sessionId, book.baseline(sessionId));
    book.observe(sessionId, names.get(sessionId), messages);
    if (book.hasQueued(sessionId)) return;
    await talkMarkRead(deps.fetchFn, sessionId);
    const seen = messages.reduce((max, message) => Math.max(max, message.event_index), book.baseline(sessionId));
    const late = await talkMessagesAfter(deps.fetchFn, sessionId, seen);
    if (book.observe(sessionId, names.get(sessionId), late) > 0) return;
    const newest = late.reduce((max, message) => Math.max(max, message.event_index), seen);
    book.advance(sessionId, newest);
  }

  // Marks a session read in the background. A failure names the session, and the next poll marks it again.
  function markSession(sessionId) {
    markReadIfDone(sessionId).then(
      () => markPending.delete(sessionId),
      (error) => {
        markPending.add(sessionId);
        failSession(sessionId, names.get(sessionId) ?? sessionId, error);
      },
    );
  }

  // Ends the connection. A waiting proposal ends with it, since a yes is heard only on the connection that asked.
  function closeConnection(record) {
    if (conn !== record) return;
    conn = null;
    endProposal();
    if (record.ready) record.socket.send(talkCompleteFrame());
    if (record.socket) record.socket.close();
  }

  function refuse() {
    notify('refused', {}, 'notice');
    showState('refused');
  }

  // A new call ends the waiting proposal before anything else, so a refused or empty call leaves none
  // waiting. A new text ends an earlier one with the same sign as any other end, since the earlier text
  // can no longer be sent.
  function onCall(record, call) {
    if (call.name !== TALK_SEND_TOOL) {
      endProposal();
      record.socket.send(talkResultFrame(call, {error: `unknown tool ${call.name}`}));
      return;
    }
    const proposed = String(call.args.text || '').trim();
    if (!proposed) {
      endProposal();
      record.socket.send(talkResultFrame(call, {error: 'text is empty'}));
      return;
    }
    if (talkContainsApprovalWord(proposed, table.approvalWords)) {
      // The refusal's own notice says the message was not sent, and carries the one sound.
      dropProposal();
      refuse();
      record.socket.send(talkResultFrame(call, {status: 'refused', reason: 'approval word; the person approves on the screen'}));
      return;
    }
    endProposal();
    proposal = {text: proposed, requestId: talkRequestId(deps.random)};
    showState('waiting');
    record.socket.send(talkResultFrame(call, {status: 'waiting for the person to say yes'}));
  }

  // The yes sends the text the page holds. A text with an approval word is refused here too, so a stored text the
  // page holds is checked the same way as a proposal.
  function confirm(sent) {
    if (talkContainsApprovalWord(sent.text, table.approvalWords)) {
      refuse();
      return;
    }
    showState('sending');
    const content = sent.stored ? sent.content : composeChiefMessage(sent.text, lastReadName, table);
    const delivery = sent.stored
      ? deliverPendingSend(sendDeps(), chief, sent.requestId, content)
      : sendChiefMessage(sendDeps(), chief, sent.requestId, content);
    delivery
      .then(() => {
        deps.cue('accepted');
        addLine(text.log.chief, sent.text);
        notify('accepted', {}, null);
        showState('sent');
      })
      .catch((error) => {
        reportError(error);
        notify('sendFailed', {reason: error.message}, 'notice');
        showState('offline', {reason: text.reason.unknown});
      });
  }

  function sendDeps() {
    return {
      fetchFn: deps.fetchFn,
      sleep: deps.sleep,
      onRetry: () => {
        notify('sendRetry', {}, null);
        showState('offline', {reason: text.reason.offline});
      },
    };
  }

  // A reading that speech or noise cut off, or that made no audio, is unread. It is read again once, from its beginning,
  // after the exchange; cut a second time, it stays unread and the page reads on.
  function cutReading(record) {
    const item = record.item;
    record.item = null;
    closeConnection(record);
    lastCut = book.cut(item) === 'queued' ? item : null;
  }

  // A skip word leaves the reply it names unread for good: the reading in progress, or else the reply the speech cut off.
  function skipReply(record) {
    const target = record.item || lastCut;
    if (!target) return;
    lastCut = null;
    book.markLeft(target);
    if (record.item === target) {
      record.item = null;
      closeConnection(record);
    }
    notify('skipped', {}, null);
  }

  // One more piece of an utterance's words: the utterance has one line, which grows as they arrive.
  function hearPiece(utterance, piece) {
    utterance.text += piece;
    const line = utterance.text.trim();
    if (!line) return;
    if (utterance.rewrite) utterance.rewrite(line);
    else utterance.rewrite = addLine(utterance.source === 'user' ? text.log.you : text.log.page, line);
  }

  // The person's words are judged whole, once their utterance has ended. It answers only the proposal that was waiting
  // when it started: one that arrived while the person spoke is neither confirmed nor ended.
  function onUserUtterance(record, utterance) {
    const said = utterance.text;
    if (proposal && proposal === utterance.heard) {
      if (talkIsWord(said, table.yesWords)) {
        const sent = proposal;
        proposal = null;
        confirm(sent);
        return;
      }
      // Any other words end the waiting proposal: it was for the text said back, not for what the person says now.
      endProposal();
    }
    // A yes that gets here sends nothing. A driver does not look at the screen, so it must sound unlike a send.
    if (talkIsWord(said, table.yesWords)) notify(proposal ? 'yesStillWaiting' : 'yesSentNothing', {}, 'notice');
    if (talkIsWord(said, table.skipWords)) {
      skipReply(record);
      return;
    }
    // Other words end the exchange that cut a reply off, so a skip word said later skips nothing from that reply.
    lastCut = null;
  }

  // Whether the person has an utterance on this connection that has not ended yet.
  function hearingUser(record) {
    return [...record.utterances.values()].some((utterance) => utterance.source === 'user');
  }

  // A connection that failed: the notice with its sound, and the next try waits longer after each failure.
  function failConnection(record) {
    notify('connectionDropped', {unsent: unsentSentence(dropProposal())}, 'notice');
    showState('offline', {reason: text.reason.unknown});
    openAttempt += 1;
    nextOpenAt = deps.now() + talkRetryDelay(openAttempt);
    closeConnection(record);
  }

  function finishReading(record) {
    const item = record.item;
    record.item = null;
    book.markSpoken(item);
    lastReadName = item.name;
    closeConnection(record);
    markSession(item.sessionId);
  }

  function onFrame(record, raw) {
    if (record !== conn) return;
    const event = talkParseFrame(raw);
    if (!event) return;
    switch (event.type) {
      case 'connected':
        record.ready = true;
        record.readyAt = deps.now();
        openAttempt = 0;
        for (const frame of preBuffer.drain()) record.socket.send(talkAudioFrame(frame));
        if (record.item) {
          deps.cue('read');
          addLine(text.log.page, talkFormat(text.log.reply, {name: record.item.name}));
          showState('reading', {name: record.item.name});
        } else {
          showState('listening');
        }
        return;
      case 'audio':
        // Audio of a turn the person cut off is dropped; the next turn of the model is the answer, and it plays.
        if (record.muted) return;
        // Silence is the model holding its line: it plays nothing and is not the model's speech.
        if (talkIsSilent(event.data)) return;
        record.lastOutputAt = deps.now();
        record.heardOutput = true;
        deps.playback.play(event.data);
        if (!record.item) showState('saying');
        return;
      case 'interrupted':
        deps.playback.stop();
        return;
      case 'transcriptStart':
        if (event.source === 'model') record.muted = false;
        record.utterances.set(event.id, {source: event.source, text: '', rewrite: null, heard: proposal});
        return;
      case 'transcriptDelta':
        hearPiece(record.utterances.get(event.id), event.text);
        return;
      case 'transcriptStop': {
        const utterance = record.utterances.get(event.id);
        record.utterances.delete(event.id);
        if (utterance.source === 'user' && utterance.text.trim()) onUserUtterance(record, utterance);
        return;
      }
      case 'call':
        onCall(record, event);
        return;
      case 'error':
        reportError(new Error(`live session error: ${JSON.stringify(event.detail)}`));
        failConnection(record);
        return;
      case 'completed':
      case 'reconnect':
        closeConnection(record);
        return;
      default:
        return;
    }
  }

  // The gateway's restart close reconnects without a notice: the next speech opens a connection that carries the talk so
  // far, and a reading it cut is read again later. The check comes before `conn` is cleared, since closeConnection
  // acts only on the current connection.
  function onClose(record, code) {
    if (record !== conn) return;
    if (code === TALK_RESTART_CODE) {
      if (record.item) cutReading(record);
      else closeConnection(record);
      return;
    }
    conn = null;
    notify('connectionDropped', {unsent: unsentSentence(dropProposal())}, 'notice');
    showState('offline', {reason: text.reason.offline});
  }

  // Opens one live session. A session with a token connects to the live service with the token in its URL; a session
  // without one connects to the server's relay, which holds the key. A reply makes the session read it first.
  async function openConnection(item) {
    const record = {id: null, socket: null, ready: false, item, utterances: new Map(), lastOutputAt: -Infinity,
      heardOutput: false, readyAt: 0, socketAt: 0};
    conn = record;
    let session;
    if (!item) restoreStored();
    const context = contextText();
    notes.length = 0;
    try {
      session = await talkCreateSession(deps.fetchFn, item ? `${item.name}: ${item.text}` : '', context);
    } catch (error) {
      // A connection that never opened ends its waiting proposal too: the model never said that text back.
      if (conn === record) conn = null;
      proposal = null;
      reportError(error);
      notify('tokenFailed', {reason: error.message}, 'notice');
      openAttempt += 1;
      nextOpenAt = deps.now() + talkRetryDelay(openAttempt);
      showState('offline', {reason: error.message});
      return;
    }
    if (conn !== record) return;
    record.id = session.id;
    const target = session.token === undefined
      ? deps.relayUrl(session.url)
      : `${session.url}?auth_token=${encodeURIComponent(session.token)}`;
    const socket = deps.openSocket(target);
    socket.binaryType = 'arraybuffer';
    record.socket = socket;
    record.socketAt = deps.now();
    socket.onopen = () => socket.send(talkConnectFrame(session.id));
    socket.onmessage = (event) => onFrame(record, event.data);
    socket.onclose = (event) => onClose(record, event.code);
  }

  // A stored message the server has not taken is put to the person again on each listening connection, until a yes
  // sends it under its stored request id. Its readback goes to the model, so the model can read it back.
  function restoreStored() {
    if (proposal || !chief) return;
    const stored = readPendingSends(chief);
    if (!stored.length) return;
    const last = stored[stored.length - 1];
    const readback = talkReadbackOf(last.content, table);
    proposal = {text: readback, content: last.content, requestId: last.request_id, stored: true};
    notes.push(talkFormat(table.notes.pending, {text: readback}));
  }

  function openFor(item) {
    if (conn) return;
    openConnection(item).catch(reportError);
  }

  function onMicChunk(samples, rate) {
    const now = deps.now();
    const resampled = talkResample(samples, rate, TALK_MIC_RATE);
    const event = detector.feed(resampled, now);
    if (event === 'start') {
      lastSpeechAt = now;
      deps.playback.stop();
      if (conn) conn.muted = true;
      if (conn && conn.item) cutReading(conn);
      if (!conn && now >= nextOpenAt) openFor(null);
    }
    if (detector.speaking()) lastSpeechAt = now;
    // The model hears the person's speech and silence, not the room: steady road noise kept the model from starting a
    // reply, so a reading under noise went unread. The speech detector decides what the model hears.
    const frame = talkFloatToPcm16Base64(detector.speaking() ? resampled : new Float32Array(resampled.length));
    const durationMs = (resampled.length * 1000) / TALK_MIC_RATE;
    if (conn && conn.ready) conn.socket.send(talkAudioFrame(frame));
    else preBuffer.push(frame, durationMs);
  }

  function startReading() {
    const item = book.next();
    if (!item) return;
    if (conn) closeConnection(conn);
    openFor(item);
  }

  // Starts the next queued reply once the person has been quiet for TALK_USER_IDLE_MS, their utterance has ended and
  // the page is not playing.
  function maybeStartReading(now) {
    const idle = now - lastSpeechAt > TALK_USER_IDLE_MS && !deps.playback.busy();
    if (idle && !proposal && (!conn || (conn.ready && !conn.item && !hearingUser(conn))) && book.next() && now >= nextOpenAt) startReading();
  }

  // Reads the open sessions and queues their new replies. Each session is read on its own: one that fails is named in
  // the notice and read again on the next poll, and the others are read and queued as usual.
  async function pollOnce() {
    polling = true;
    const started = deps.now();
    try {
      const rows = await talkOpenSessions(deps.fetchFn);
      forgetClosed(rows);
      const fresh = [];
      for (const row of rows) {
        try {
          if (!names.has(row.id)) {
            const baseline = await talkBaselineAt(deps.fetchFn, row.id, startedAtMs);
            names.set(row.id, row.name);
            book.setBaseline(row.id, baseline);
          }
          if (!row.has_unread && !failed.has(row.id)) continue;
          fresh.push({row, messages: await talkMessagesAfter(deps.fetchFn, row.id, book.baseline(row.id))});
        } catch (error) {
          failSession(row.id, row.name, error);
        }
      }
      // The whole poll is read before any reply is queued, so the next reply is the one that arrived first.
      for (const {row, messages} of fresh) {
        try {
          book.observe(row.id, row.name, messages);
          passSession(row.id);
        } catch (error) {
          failSession(row.id, row.name, error);
        }
      }
      for (const sessionId of markPending) {
        if (!book.hasQueued(sessionId) && !book.hasLeft(sessionId)) markSession(sessionId);
      }
      // A reply the poll just queued is read now, not at the page's next timer tick.
      maybeStartReading(deps.now());
    } catch (error) {
      reportError(error);
      notify('listFailed', {reason: error.message}, 'notice');
    } finally {
      polling = false;
      nextPollAt = started + TALK_POLL_MS;
    }
  }

  // The baselines of the sessions open at the start, read beside it rather than inside it: the first poll, due at
  // once, walks the same tree for every session not yet named, so the start waits on neither. A reply that arrives
  // in between is still new, anchored at startedAtMs.
  async function warmBaselines() {
    if (polling) return;
    const rows = await talkOpenSessions(deps.fetchFn);
    for (const row of rows) {
      if (names.has(row.id)) continue;
      try {
        // A reply that arrives while the baselines are read is new, as it is for a session first seen later.
        const baseline = await talkBaselineAt(deps.fetchFn, row.id, startedAtMs);
        names.set(row.id, row.name);
        book.setBaseline(row.id, baseline);
      } catch (error) {
        // The session takes its baseline at the next poll, as a session first seen after the start does.
        failSession(row.id, row.name, error);
      }
    }
  }

  // Starts listening for the chief `chiefId`. A stored message that the server has not taken is put to the person
  // first: the next yes sends it, under its own request id. Resolves true once listening, false when the microphone
  // refused or is blocked (its notice names the cause and the fix), and null when a pause or an end superseded the
  // wait: the microphone that opened late is closed again and the state the pause or end left stands.
  async function startListening(chiefId) {
    if (!chiefId) throw new Error('no chief session is chosen');
    chief = chiefId;
    mode = 'listening';
    startedAtMs = deps.wallNow();
    deps.wakeLock.acquire();
    // The microphone's answer can wait on the browser's permission prompt: the screen says the start is under way.
    showState('starting');
    try {
      await deps.mic.start(onMicChunk);
    } catch (error) {
      reportError(error);
      if (mode !== 'listening') return null;
      mode = 'idle';
      deps.wakeLock.release();
      const key = error && error.name === 'NotAllowedError' ? 'micBlocked' : 'micFailed';
      notify(key, {reason: error.message}, 'notice');
      showState('offline', {reason: text.reason.unknown});
      return false;
    }
    if (mode !== 'listening') {
      deps.mic.stop();
      return null;
    }
    nextPollAt = 0;
    showState('listening');
    openFor(null);
    warmBaselines().catch(reportError);
    return true;
  }

  return {
    start: startListening,

    stop() {
      mode = 'idle';
      if (conn) closeConnection(conn);
      deps.mic.stop();
      deps.playback.stop();
      deps.wakeLock.release();
      showState('idle');
    },

    // The page is hidden: nothing listens or speaks until resume.
    pause() {
      if (mode !== 'listening') return;
      mode = 'paused';
      unsentWhileHidden = dropProposal();
      if (conn) closeConnection(conn);
      deps.mic.stop();
      deps.playback.stop();
      deps.wakeLock.release();
      showState('paused');
    },

    async resume() {
      if (mode !== 'paused') return;
      mode = 'listening';
      deps.wakeLock.acquire();
      notes.push(table.notes.resumed);
      notify('resumed', {unsent: unsentSentence(unsentWhileHidden)}, 'notice');
      unsentWhileHidden = false;
      try {
        await deps.mic.start(onMicChunk);
      } catch (error) {
        reportError(error);
        // A pause or an end during the wait owns the state now; only a failure of a live resume reports.
        if (mode !== 'listening') return;
        mode = 'paused';
        deps.wakeLock.release();
        notify('micFailed', {reason: error.message}, 'notice');
        showState('offline', {reason: text.reason.unknown});
        return;
      }
      if (mode !== 'listening') {
        deps.mic.stop();
        return;
      }
      showState('listening');
      openFor(null);
    },

    // Called by the page's timer. It closes a quiet connection, ends a reading, starts the next queued reply and polls.
    tick() {
      if (mode !== 'listening') return;
      const now = deps.now();
      if (conn && conn.socket && !conn.ready && now - conn.socketAt > TALK_CONNECT_MS) failConnection(conn);
      if (conn && conn.ready && !conn.item && now - Math.max(lastSpeechAt, conn.lastOutputAt, conn.readyAt) > TALK_QUIET_MS) {
        closeConnection(conn);
      }
      if (conn && conn.item && conn.ready) {
        // A reading ends when its audio has played out: the model may send all of it before the page plays it.
        if (conn.heardOutput && now - conn.lastOutputAt > TALK_READ_QUIET_MS && !deps.playback.busy()) {
          finishReading(conn);
        } else if (!conn.heardOutput && now - conn.readyAt > TALK_READ_START_MS) {
          cutReading(conn);
        }
      }
      maybeStartReading(now);
      if (now >= nextPollAt && !polling) pollOnce().catch(reportError);
    },

    // The page's retry button: after a failed microphone it starts again; otherwise the connection is opened again.
    async retry() {
      if (mode === 'idle' && chief) {
        await startListening(chief);
        return;
      }
      if (mode !== 'listening') return;
      nextOpenAt = 0;
      openAttempt = 0;
      openFor(book.next());
    },

    // Read-only views for the tests and the page's status line.
    state() {
      return {mode, chief, proposal: proposal ? {text: proposal.text, requestId: proposal.requestId} : null,
        queued: book.queuedCount(), reading: conn && conn.item ? conn.item.name : null, connected: Boolean(conn && conn.ready)};
    },
  };
}
