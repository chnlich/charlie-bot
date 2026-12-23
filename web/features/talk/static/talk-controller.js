// The talk page's controller: the live connection, the reply reader and the send to the chief. It has no DOM. The page
// hands it the browser's parts (fetch, socket, microphone, speaker, cue sounds, screen, wake lock, clock), so the
// browser tests run it with fakes. The model proposes a text through its call, and the page proposes the transcript of
// words that led to no call. The page says the proposed text back itself (talk-readback.js) and decides whether it is
// sent. The model's speech plays only while it reads a reply.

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
// How long the page keeps the words said while no connection is ready, and retries for them, from the first attempt.
const TALK_GIVE_UP_MS = 20000;
// A waiting message whose speech has not begun within this time is dropped, since the person has not heard it.
const TALK_SAY_START_MS = 10000;
// The quiet after the person's words that the model has for its call, before the page proposes their transcript. The
// call takes a few seconds; the quiet close (TALK_QUIET_MS) comes later.
const TALK_NO_MESSAGE_MS = 6000;
// Speech this long counts as words even before the service writes any: a bump or a cue tone is shorter.
const TALK_WORDS_MS = 500;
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
  // Words said while no connection is ready are kept for as long as the page retries for them.
  const preBuffer = talkPreBuffer(TALK_GIVE_UP_MS);
  // Set while the person's speech waits for a ready connection, with the time of the first attempt for it.
  let pending = null;
  // Set when the waiting words were dropped, so the rest of that speech is not kept for a later connection.
  let wordsDropped = false;
  const names = new Map();
  const lines = [];
  let mode = 'idle';
  let chief = null;
  let conn = null;
  // The message waiting for a yes. It lives only as long as its connection, and any other speech ends it. `playedAt` is
  // when its speech began to play, or null before that.
  let proposal = null;
  // The person's words that have led to no call yet, with when they ended, or null.
  let unheard = null;
  // Whether the speech detector heard words since the last finished transcript or call.
  let unwritten = false;
  // The start of the speech last counted, so that each stretch of speech counts once: a transcript that finishes before
  // the detector's quiet must not be undone by the same speech.
  let countedSpeechAt = -Infinity;
  // When the speech detector last heard speech begin.
  let speechStartedAt = -Infinity;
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
  // What that notice still says once the talk has ended: null when it only promises what the running talk does.
  let noticeAfterEnd = null;
  // Sessions whose spoken reply was not marked read: the next poll marks them again.
  const markPending = new Set();

  function showState(key, args) {
    deps.ui.showState(talkFormat(text.state[key], args || {}), key);
  }

  function showLine(line, afterEnd = line) {
    deps.ui.showNotice(line);
    shownNotice = line;
    noticeAfterEnd = afterEnd;
    return line;
  }

  function notify(key, args, sound) {
    if (sound) deps.cue(sound);
    const line = talkFormat(text.notice[key], args || {});
    if (key === 'tokenFailed' || key === 'listFailed') return showLine(line, null);
    // A dropped connection promises to reconnect; a message it took with it stays unsent.
    if (key === 'connectionDropped') return showLine(line, args.unsent ? text.notice.notSent : null);
    return showLine(line);
  }

  // The ended talk retries and listens no more, so the notice on the screen stops saying that it does.
  function settleNotice() {
    if (shownNotice === null || shownNotice === noticeAfterEnd) return;
    if (noticeAfterEnd !== null) {
      showLine(noticeAfterEnd);
      return;
    }
    deps.ui.hideNotice();
    shownNotice = null;
  }

  // Clears the waiting proposal, if one waits, and reports whether one did. A caller that raises its own notice for the
  // drop carries the not-sent sentence in that notice (see unsentSentence).
  function dropProposal() {
    const waiting = proposal;
    proposal = null;
    if (waiting && waiting.readback) waiting.readback.stop();
    return waiting !== null;
  }

  // Drops the words that end with `record`, the connection or null when none is open: those that wait for a call, and,
  // unless it reads a reply, those with no finished transcript yet. Reports whether there were any.
  function dropWords(record) {
    let words = unheard !== null;
    unheard = null;
    if (!record || record.listening) {
      words = words || unwritten || Boolean(record && hearingUser(record));
      unwritten = false;
      // Counted here, so the close that follows does not report them again. The record takes no further frames.
      if (record) record.utterances.clear();
    }
    return words;
  }

  // The words that wait for a connection are given up: none of their audio goes to a later one.
  function forgetPending() {
    pending = null;
    unwritten = false;
    countedSpeechAt = speechStartedAt;
    preBuffer.drain();
    wordsDropped = true;
  }

  // Whether this connection's end is retried: it carries no reply, never got ready, and the person's words wait for it.
  function retries(record) {
    return !record.ready && !record.item && pending !== null;
  }

  function delayNextOpen() {
    openAttempt += 1;
    nextOpenAt = deps.now() + talkRetryDelay(openAttempt);
  }

  // Ends one attempt for the waiting words, which stay buffered; the timer opens the next one. A restored message is
  // restored again by that attempt.
  function retryLater(record) {
    conn = null;
    dropProposal();
    if (record.socket) record.socket.close();
    delayNextOpen();
    showState('connecting');
  }

  // No connection got ready in time: one notice, and the next speech opens one at once.
  function giveUp() {
    const record = conn;
    const unsent = [dropWords(record), dropProposal()].includes(true);
    conn = null;
    if (record && record.socket) record.socket.close();
    forgetPending();
    openAttempt = 0;
    nextOpenAt = 0;
    notify('connectionDropped', {unsent: unsentSentence(unsent)}, 'notice');
    showState('offline', {reason: text.reason.unknown});
  }

  // The speech that just began has no ready connection: its words wait for one.
  function awaitConnection(now) {
    pending ??= {since: conn ? conn.openedAt : now};
    if (conn) return;
    if (now >= nextOpenAt) openFor(null);
    else showState('connecting');
  }

  // Says the waiting message back. A yes answers it only once its speech has begun to play.
  function readBack(waiting) {
    showState('waiting');
    waiting.saidAt = deps.now();
    waiting.readback = talkReadback({
      fetchFn: deps.fetchFn,
      playback: deps.playback,
      text: waiting.text,
      speaking: () => detector.speaking(),
      onAudible: () => {
        waiting.playedAt = deps.now();
        addLine(text.log.page, `${table.sentences.lead}${waiting.text} ${table.sentences.confirm}`);
      },
      onFail: (error) => failReadback(waiting, error),
    });
  }

  function failReadback(waiting, error) {
    if (proposal !== waiting) return;
    reportError(error);
    dropProposal();
    showState(mode);
    notify('readbackFailed', {}, 'notice');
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
      failureLine = showLine([...failed.values()].join(' '), null);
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

  // The context the next connection carries: the newest lines of the talk.
  function contextText() {
    const recent = lines.slice(-TALK_CONTEXT_LINES).map((entry) => `${entry.label}: ${entry.line}`).join('\n');
    return recent.slice(-TALK_CONTEXT_CHARS);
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
    // A yes and a call are heard only on the connection that had the words. One notice covers both kinds of loss.
    const words = dropWords(record);
    const waiting = dropProposal();
    if (waiting) showState(mode);
    if (words || waiting) notify('notSent', {}, 'notice');
    if (record.ready) record.socket.send(talkCompleteFrame());
    if (record.socket) record.socket.close();
  }

  function refuse() {
    notify('refused', {}, 'notice');
    showState('refused');
  }

  // Puts a text to the person: refused when it holds an approval word, else said back to wait for a yes. It answers the
  // words that waited for a call and the utterance still open. Returns whether the text now waits.
  function propose(record, proposed) {
    unheard = null;
    for (const utterance of record.utterances.values()) utterance.answered = true;
    if (talkContainsApprovalWord(proposed, table.approvalWords)) {
      // The refusal's own notice says the message was not sent, and carries the one sound.
      dropProposal();
      refuse();
      return false;
    }
    endProposal();
    proposal = {text: proposed, requestId: talkRequestId(deps.random), playedAt: null};
    readBack(proposal);
    return true;
  }

  // A new call ends the waiting proposal before anything else, so a refused or empty call leaves none
  // waiting. A new text ends an earlier one with the same sign as any other end, since the earlier text
  // can no longer be sent. A call for words whose transcript the page already proposed changes nothing:
  // the person has heard that text, and a yes sends it.
  function onCall(record, call) {
    const answer = (result) => record.socket.send(talkResultFrame(call, result));
    // A call that passes on a bare refusal changes nothing: the utterance's own end gives the notice.
    if (call.name === TALK_SEND_TOOL && talkIsWord(String(call.args.text || ''), table.refusalWords)) {
      answer({status: 'refused', reason: 'the person said no'});
      return;
    }
    unwritten = false;
    if (record.pageProposed) {
      answer({status: 'the page has already taken these words'});
      return;
    }
    if (call.name !== TALK_SEND_TOOL) {
      endProposal();
      answer({error: `unknown tool ${call.name}`});
      return;
    }
    const proposed = String(call.args.text || '').trim();
    if (!proposed) {
      endProposal();
      answer({error: 'text is empty'});
      return;
    }
    answer(propose(record, proposed)
      ? {status: 'waiting for the person to say yes'}
      : {status: 'refused', reason: 'approval word; the person approves on the screen'});
  }

  // The model made no call for the person's words in time, so their transcript is the proposed text.
  function proposeUnheard() {
    const said = unheard.text;
    unheard = null;
    if (!talkNormalize(said)) {
      notify('nothingTaken', {}, 'notice');
      return;
    }
    conn.pageProposed = true;
    propose(conn, said);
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
    if (!target) return false;
    lastCut = null;
    book.markLeft(target);
    if (record.item === target) {
      record.item = null;
      closeConnection(record);
    }
    notify('skipped', {}, null);
    return true;
  }

  // One more piece of an utterance's words: the utterance has one line, which grows as they arrive.
  function hearPiece(utterance, piece) {
    utterance.text += piece;
    const line = utterance.text.trim();
    if (!line) return;
    if (utterance.rewrite) utterance.rewrite(line);
    else utterance.rewrite = addLine(utterance.source === 'user' ? text.log.you : text.log.page, line);
  }

  // The person's words are judged whole, once their utterance has ended. A refusal drops the waiting message and the
  // words that wait for a call. A yes answers only the message that was waiting
  // and already playing when the utterance started. Other words end the message that was waiting when they started, and
  // wait for a call unless one has answered them. Words said before an earlier utterance got its call join them.
  function onUserUtterance(record, utterance) {
    const said = utterance.text;
    const yes = talkIsWord(said, table.yesWords);
    unwritten = false;
    if (talkIsWord(said, table.refusalWords)) {
      unheard = null;
      lastCut = null;
      if (proposal) endProposal();
      else notify('nothingTaken', {}, 'notice');
      return;
    }
    let ended = false;
    if (proposal && proposal === utterance.heard) {
      if (yes && utterance.answers) {
        const sent = proposal;
        dropProposal();
        confirm(sent);
        return;
      }
      if (!yes) {
        endProposal();
        ended = true;
      }
    }
    // A yes that gets here sends nothing. A driver does not look at the screen, so it must sound unlike a send.
    if (yes) notify(proposal ? 'yesStillWaiting' : 'yesSentNothing', {}, 'notice');
    const skip = talkIsWord(said, table.skipWords);
    if (skip && skipReply(record)) return;
    // A skip word that found nothing to skip, and ended no message, still gets its sign.
    if (skip && !ended && !proposal) notify('nothingTaken', {}, 'notice');
    // Other words end the exchange that cut a reply off, so a skip word said later skips nothing from that reply.
    lastCut = null;
    if (yes || skip || utterance.answered || proposal) return;
    // One word alone may be a misheard yes, so it is never proposed. After the notice that it ended a message it needs
    // no second one; otherwise it waits for a call like any words and ends in the "nothing taken" notice.
    const single = talkIsOneWord(said);
    if (single && ended) return;
    const words = [unheard?.text, single ? '' : said.trim()].filter(Boolean).join(' ');
    unheard = {text: words, endedAt: deps.now()};
  }

  // Whether the person has an utterance on this connection that has not ended yet.
  function hearingUser(record) {
    return [...record.utterances.values()].some((utterance) => utterance.source === 'user');
  }

  // A connection that failed: the notice with its sound, and the next try waits longer after each failure. An attempt
  // for waiting words is retried without a notice.
  function failConnection(record) {
    if (retries(record)) {
      retryLater(record);
      return;
    }
    const unsent = [dropWords(record), dropProposal()].includes(true);
    notify('connectionDropped', {unsent: unsentSentence(unsent)}, 'notice');
    showState('offline', {reason: text.reason.unknown});
    delayNextOpen();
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
        pending = null;
        for (const frame of preBuffer.drain()) record.socket.send(talkAudioFrame(frame));
        if (record.item) {
          deps.cue('read');
          addLine(text.log.page, talkFormat(text.log.reply, {name: record.item.name}));
          showState('reading', {name: record.item.name});
        } else {
          showState('listening');
          // A message restored from before a reload or a drop is said back like a new one.
          if (proposal && !proposal.readback) readBack(proposal);
        }
        return;
      case 'audio':
        // The model speaks only a reply it reads. On a connection that listens its speech is never played.
        // Silence is the model holding its line: it plays nothing and is not the model's speech.
        if (!record.item || talkIsSilent(event.data)) return;
        record.lastOutputAt = deps.now();
        record.heardOutput = true;
        deps.playback.play(event.data);
        return;
      case 'interrupted':
        if (record.item) deps.playback.stop();
        return;
      case 'transcriptStart':
        record.utterances.set(event.id, {source: event.source, text: '', rewrite: null, heard: proposal, answered: false,
          answers: Boolean(proposal && proposal.playedAt !== null && speechStartedAt > proposal.playedAt)});
        return;
      case 'transcriptDelta': {
        const utterance = record.utterances.get(event.id);
        // What the model says on a listening connection is not heard, so it enters no log and no context.
        if (utterance.source === 'user' || record.item) hearPiece(utterance, event.text);
        // Words other than a yes are new words, so a call after them is theirs.
        if (utterance.source === 'user' && !talkBeginsWord(utterance.text, table.yesWords)) record.pageProposed = false;
        return;
      }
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
        if (retries(record)) retryLater(record);
        else closeConnection(record);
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
    if (retries(record)) {
      retryLater(record);
      return;
    }
    if (code === TALK_RESTART_CODE) {
      if (record.item) cutReading(record);
      else closeConnection(record);
      return;
    }
    conn = null;
    const unsent = [dropWords(record), dropProposal()].includes(true);
    notify('connectionDropped', {unsent: unsentSentence(unsent)}, 'notice');
    showState('offline', {reason: text.reason.offline});
  }

  // Opens one live session. A session with a token connects to the live service with the token in its URL; a session
  // without one connects to the server's relay, which holds the key. A reply makes the session read it first.
  async function openConnection(item) {
    const record = {id: null, socket: null, ready: false, item, listening: !item, utterances: new Map(), lastOutputAt: -Infinity,
      heardOutput: false, openedAt: deps.now(), readyAt: 0, socketAt: 0, pageProposed: false};
    conn = record;
    let session;
    if (!item) restoreStored();
    const context = contextText();
    try {
      session = await talkCreateSession(deps.fetchFn, item ? `${item.name}: ${item.text}` : '', context);
    } catch (error) {
      // An attempt that was already ended (a timeout, an end of the talk) has nothing left to report.
      if (conn !== record) return;
      reportError(error);
      // A 4xx answer is a refusal that a retry cannot cure.
      const refused = error.status >= 400 && error.status < 500;
      if (!refused && retries(record)) {
        retryLater(record);
        return;
      }
      // A connection that never opened ends its waiting proposal too: nothing said that text back.
      conn = null;
      proposal = null;
      if (pending) forgetPending();
      notify('tokenFailed', {reason: error.message}, 'notice');
      delayNextOpen();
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
  // sends it under its stored request id. It is said back once the connection is up.
  function restoreStored() {
    if (proposal || !chief) return;
    const stored = readPendingSends(chief);
    if (!stored.length) return;
    const last = stored[stored.length - 1];
    const readback = talkReadbackOf(last.content, table);
    proposal = {text: readback, content: last.content, requestId: last.request_id, stored: true, playedAt: null};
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
      speechStartedAt = now;
      wordsDropped = false;
      deps.playback.stop();
      // Speech cuts the message's speech off once it plays; before that the speech waits for quiet.
      if (proposal && proposal.playedAt !== null) proposal.readback.stop();
      if (conn && conn.item) cutReading(conn);
      if (!(conn && conn.ready)) awaitConnection(now);
    }
    if (detector.loudMs() >= TALK_WORDS_MS && countedSpeechAt !== speechStartedAt) {
      countedSpeechAt = speechStartedAt;
      unwritten = true;
    }
    if (detector.speaking()) lastSpeechAt = now;
    else if (proposal && proposal.readback) proposal.readback.flush();
    // The model hears the person's speech and silence, not the room: steady road noise kept the model from starting a
    // reply, so a reading under noise went unread. The speech detector decides what the model hears.
    const silent = detector.silent();
    const frame = talkFloatToPcm16Base64(silent ? new Float32Array(resampled.length) : resampled);
    const durationMs = (resampled.length * 1000) / TALK_MIC_RATE;
    if (conn && conn.ready) conn.socket.send(talkAudioFrame(frame));
    else preBuffer.push(frame, durationMs, !silent && !wordsDropped);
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
    const free = !conn || (conn.ready && !conn.item && !hearingUser(conn) && !unwritten);
    if (idle && !pending && !proposal && !unheard && free && book.next() && now >= nextOpenAt) startReading();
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
      // A start the microphone refused is already idle, and its notice names the fix.
      if (mode !== 'idle') settleNotice();
      mode = 'idle';
      if (conn) closeConnection(conn);
      // Words that wait between two attempts have no connection whose close would report them.
      else if (dropWords(null)) notify('notSent', {}, 'notice');
      pending = null;
      unwritten = false;
      deps.mic.stop();
      preBuffer.drain();
      deps.playback.stop();
      deps.wakeLock.release();
      showState('idle');
    },

    // The page is hidden: nothing listens or speaks until resume.
    pause() {
      if (mode !== 'listening') return;
      mode = 'paused';
      unsentWhileHidden = [dropWords(conn), dropProposal()].includes(true);
      if (conn) closeConnection(conn);
      pending = null;
      deps.mic.stop();
      preBuffer.drain();
      deps.playback.stop();
      deps.wakeLock.release();
      showState('paused');
    },

    async resume() {
      if (mode !== 'paused') return;
      mode = 'listening';
      deps.wakeLock.acquire();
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
      if (pending && now - pending.since >= TALK_GIVE_UP_MS) giveUp();
      // The wait runs from the socket's opening, or from the session request while that has no answer.
      if (conn && !conn.ready && now - (conn.socket ? conn.socketAt : conn.openedAt) > TALK_CONNECT_MS) {
        failConnection(conn);
      }
      if (pending && !conn && now >= nextOpenAt) openFor(null);
      const notYetSaid = Boolean(proposal && proposal.readback && proposal.playedAt === null);
      if (notYetSaid && now - proposal.saidAt > TALK_SAY_START_MS) {
        failReadback(proposal, new Error('the speech did not begin in time'));
      }
      // The quiet window for the yes runs from the end of the message's speech.
      if (conn && !conn.item && deps.playback.busy()) conn.lastOutputAt = now;
      if (unheard && !hearingUser(conn) && !detector.speaking() &&
        now - Math.max(unheard.endedAt, lastSpeechAt) > TALK_NO_MESSAGE_MS) {
        proposeUnheard();
      }
      // Words that wait for a call hold the connection too: a late transcript can end after the quiet window began.
      if (conn && conn.ready && !conn.item && !unheard && !(proposal && proposal.readback && proposal.playedAt === null) &&
        now - Math.max(lastSpeechAt, conn.lastOutputAt, conn.readyAt) > TALK_QUIET_MS) {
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
      openFor(pending ? null : book.next());
    },

    // Read-only views for the tests and the page's status line.
    state() {
      return {mode, chief, proposal: proposal ? {text: proposal.text, requestId: proposal.requestId} : null,
        queued: book.queuedCount(), reading: conn && conn.item ? conn.item.name : null, connected: Boolean(conn && conn.ready)};
    },
  };
}
