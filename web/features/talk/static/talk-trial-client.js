// The trial talk's controller, with no DOM: the socket to the front through the server's relay, the person's speech
// marked by the ears, the front's audio, the talk's lines to the trial session and the session's results back to the
// front. While it runs it also has the server follow the other sessions. The page hands it the browser's parts.

const TALK_TRIAL_REPLACED = 'a newer talk relay replaced this one';
const TALK_TRIAL_POLL_MS = 1000;
// How often the server is asked to send the trial session what is new in the other sessions.
const TALK_TRIAL_LOOK_MS = 15000;
// Frames kept while no socket is ready: about a minute of speech.
const TALK_TRIAL_HELD_FRAMES = 700;
// The front's turn counts as over this long after its last audio or words when no turn end arrives.
const TALK_TRIAL_TURN_QUIET_MS = 8000;
// Microphone blocks older than this are not waited for any more: the microphone has stalled.
const TALK_TRIAL_MIC_STALL_MS = 2500;
// The front's audio spans are kept this long for blocks that arrive late, past the capture's largest backlog.
const TALK_TRIAL_SPAN_KEEP_MS = 15000;
// A sound during the hold is judged noise when the service has said nothing this long after its end.
const TALK_TRIAL_UNCLEAR_MS = 800;
// After an end mark, the speech that follows waits for the service's first message about the ended speech, or this
// long: a start that reaches the service before that message is lost. A sound without words gets no such message,
// so the limit is what releases the speech after it.
const TALK_TRIAL_FIRST_MSG_MS = 1000;
// The service closes a session it gets no frame from for 120 s, and socket pings do not count. A ready socket with
// nothing sent for this long gets a frame of silence.
const TALK_TRIAL_IDLE_MS = 40000;

// `deps`: fetchFn, openSocket(url), relayUrl(path), mic, playback, storage, now(), sleep(ms), random(),
// report(error), ui {showState(key, line), line(speaker, text, id), notice(text), looked(data)}, ended(reason).
function createTalkTrialClient(deps, sessionId) {
  const replies = createTalkReplies(deps, sessionId);
  const outbox = createTalkOutbox({...deps, onRefused: (error, requestId) => {
    replies.refused(requestId);
    deps.ui.notice(`Not sent: ${error.message}`);
  }, onSending: replies.sending, onSent: replies.sent}, sessionId);
  // The front's audio as {from, to, rms} spans of 100 ms, for the echo gate and for "the front is speaking".
  let spans = [];
  let playEnd = 0;
  const pause = createTalkTrialPause();
  const ears = createTalkEars((from, to) => {
    let level = null;
    for (const span of spans) if (span.to > from && span.from < to) level = Math.max(level ?? 0, span.rms);
    return level;
  });
  let socket = null;
  let ready = false;
  let running = false;
  let attempt = 0;
  // The person's name, as the server's newest answer gave it.
  let userName = null;
  // Frames waiting for a ready socket, and the frames of the utterance in progress, sent again after a drop.
  let held = [];
  let utterance = null;
  // The speech after an end mark waits for the service's first message about the ended speech: {until, frames}
  // while it waits, null otherwise. Each end mark the socket takes arms the next wait.
  let speechHold = null;
  // When the socket last took a frame.
  let sentAt = 0;
  // Whether the service's turn that began before the newest end mark is still open: its messages are not the
  // first about the ended speech. A turn opens on its first message with content and closes at turnComplete.
  let turnOpen = false;
  let lastWordsAt = null;
  // The front's answer frames held back from the speaker and the screen, or null while they pass as they arrive. It
  // holds from the start of the person's speech until the quiet after it has lasted until `releaseAt`.
  let answer = null;
  let releaseAt = 0;
  // When the newest microphone block that was taken had been recorded.
  let heardTo = -Infinity;
  // A sound that began while the front owed an answer (one held, one to the person's words or a result's not yet
  // arrived) may hold words. While `unclear`, the service may still say what the sound held. It stays set through the
  // sound's activity and `TALK_TRIAL_UNCLEAR_MS` past its end.
  let unclear = false;
  let unclearUntil = 0;
  // Whether any of the front's audio played since the person's last speech ended.
  let played = false;
  let modelBusy = false;
  let lastModelAt = 0;
  let heard = '';
  let said = '';
  // The screen's line numbers, one count a side: the person's line ends while the front's answer still grows.
  let heardId = 0;
  let saidId = 0;
  let polledAt = -Infinity;
  let polling = false;
  let lookedAt = -Infinity;
  let looking = false;
  // Drops the turns of the front that are not for him to hear (talk-trial-drop.js).
  const gate = createTalkTrialGate({now: deps.now, play: playAudio, show: showSaid, stop: stopPlayback});
  // The results handed to the front together and not yet heard: {items, from, ended, said, stale}, where `from` is when
  // their telling's audio starts, `ended` says the front's turn is over, so all its audio is in the play queue, `said` is the front's words of
  // it, `stale` says the service had not closed the turn before it, whose end is then not this one's, and `dropped`
  // says the front's turn for it was dropped, so it told nothing.
  let telling = null;
  // A cut handover counts as told once the service transcribes words and the front does not skip them. `waiting`
  // holds his answers that were ready when the unjudged speech first ended, or is null; they count as told with it. A
  // later sound may be a noise, so its end adds none. `judged` is the front's verdict on the newest speech,
  // 'replied' or 'skipped', once it has one. Its telling of a result is no reply.
  let cut = [];
  let cutUntil = 0;
  let waiting = null;
  let transcribed = false;
  let judged = null;
  // A noise cut or a skip retries: the oldest text of a cut handover counts as told at its second cut.
  const cutOnce = new Set();
  const stoppedOnce = new Set();
  // Each result of a stopped or dropped handover with the form of its retry: in full after a drop, or from where the
  // telling stopped.
  const retryForms = new Map();

  const frontSpeaking = () => deps.now() < playEnd;
  // Whether the microphone's audio up to `time` has been taken. After a busy spell the blocks arrive late, and no
  // decision about quiet is made before they are in.
  const heardUntil = (time) => heardTo >= time || (deps.now() >= time && deps.now() - heardTo > TALK_TRIAL_MIC_STALL_MS);

  function state(key, line) {
    deps.ui.showState(key, line);
  }

  function send(frame) {
    if (speechHold) {
      speechHold.frames.push(frame);
      return;
    }
    if (ready) {
      socket.send(frame);
      sentAt = deps.now();
      if (frame === talkTrialFrames.activityEnd()) {
        speechHold = {until: deps.now() + TALK_TRIAL_FIRST_MSG_MS, frames: []};
      }
      return;
    }
    held.push(frame);
    if (held.length > TALK_TRIAL_HELD_FRAMES) held.shift();
  }

  // Sends the speech the hold kept, in order and at once. An end mark inside it arms the next wait, so a pause
  // inside the held speech waits the same way.
  function releaseSpeechHold() {
    if (!speechHold) return;
    const frames = speechHold.frames;
    speechHold = null;
    for (const frame of frames) send(frame);
  }

  // Notes one frame of the service's and answers whether it is the first message about the speech whose end mark
  // the page last sent. Only serverContent messages count, and a message of a turn that was already open does
  // not: the turn's own turnComplete closes it without counting, and `interrupted` leaves it open since the
  // turn's turnComplete still follows.
  function serviceMessage(frame, events) {
    if (!frame.serverContent) return false;
    if (turnOpen) {
      if (events.some((event) => event.type === 'turnComplete')) turnOpen = false;
      return false;
    }
    // A transcript can trail its completed turn. Opening another one would consume the next telling's end.
    const opens = events.some((event) => event.type === 'audio' || event.type === 'said'
      || (event.type === 'heard' && !judged));
    turnOpen = opens && !events.some((event) => event.type === 'turnComplete');
    return true;
  }

  function finishHeard() {
    if (heard.trim()) {
      outbox.add('User', heard);
      heardId += 1;
    }
    heard = '';
  }

  function finishSaid() {
    if (said.trim()) {
      outbox.add('Voice', said);
      saidId += 1;
    }
    said = '';
  }

  // Closes the gate's turn. A dropped answer to a result told nothing of it.
  function endGate() {
    const verdict = gate.hasContent();
    const dropped = gate.end();
    if (verdict && !telling) judged = 'replied';
    if (dropped) judged = 'skipped';
    if (transcribed && verdict) settleSpeech(!dropped);
    else if (dropped) waiting = null;
    if (!dropped || !telling || telling.stale) return;
    telling.dropped = true;
    telling.from = null;
  }

  function showSaid(words) {
    if (!telling) judged = 'replied';
    if (transcribed) settleSpeech(true);
    said += words;
    if (telling) telling.said += words;
    deps.ui.line('Talk', said, `t${saidId}`);
  }

  // Forgets the held answer. A turn whose end goes with it is over for the gate too.
  function discardAnswer() {
    if (answer?.some((event) => event.type === 'turnComplete')) gate.reset();
    else gate.mute();
    answer = [];
  }

  function finishTurn() {
    endGate();
    finishHeard();
    finishSaid();
    modelBusy = transcribed;
    if (telling) telling.ended = true;
  }

  function told(items) {
    for (const item of items) replies.told(item.index);
  }

  function cutResult() {
    if (!telling) return;
    const {items, from, ended} = telling;
    telling = null;
    if (from === null || from > deps.now()) return;
    cut = items;
    cutUntil = deps.now() + TALK_TRIAL_UNCLEAR_MS;
    gate.reset();
    // For a cut without words: half of one result's telling is enough, half of several leaves the later ones unheard.
    if (items.length === 1 && ended && deps.now() - from >= (playEnd - from) / 2) return told(items);
    if (cutOnce.has(items[0].index)) told(items.slice(0, 1));
    else cutOnce.add(items[0].index);
  }

  function settleSpeech(accepted, confirmed = true) {
    if (accepted && transcribed) {
      told(cut);
      // Without a verdict the transcript may belong to earlier speech. Only the audible cut is certain.
      if (confirmed) told(waiting ?? []);
    }
    transcribed = false;
    waiting = null;
    cut = [];
  }

  function playAudio(data) {
    played = true;
    const samples = talkPcm16Base64ToFloat(data);
    const slice = TALK_OUT_RATE / 10;
    let at = Math.max(deps.now(), playEnd);
    if (telling && telling.from === null) telling.from = at;
    for (let from = 0; from < samples.length; from += slice) {
      const part = samples.subarray(from, from + slice);
      const to = at + part.length / TALK_OUT_RATE * 1000;
      spans.push({from: at, to, rms: talkPlayedRms(talkRms(part))});
      at = to;
    }
    playEnd = at;
    spans = spans.filter((span) => span.to > deps.now() - TALK_TRIAL_SPAN_KEEP_MS);
    deps.playback.play(data);
  }

  function stopPlayback() {
    deps.playback.stop();
    const now = deps.now();
    spans = spans.filter((span) => span.from < now).map((span) => ({...span, to: Math.min(span.to, now)}));
    playEnd = Math.min(playEnd, now);
  }

  // New words discard the held frames. The verdict decides which queued answers survive.
  function dropAnswer() {
    discardAnswer();
    unclear = false;
    telling = null;
  }

  // Passes the held answer on once the person has been quiet long enough and no sound waits for its verdict. Late
  // microphone blocks can put the end of the hold before the service has had time to judge.
  function release() {
    if (unclear && deps.now() > unclearUntil) unclear = false;
    if (!answer || utterance || unclear || !heardUntil(releaseAt)) return;
    const frames = answer;
    answer = null;
    frames.forEach(onEvent);
  }

  function onEvent(event) {
    if (answer && (event.type === 'audio' || event.type === 'said' || event.type === 'turnComplete')) {
      lastModelAt = deps.now();
      answer.push(event);
    } else if (event.type === 'ready') {
      ready = true;
      sentAt = deps.now();
      attempt = 0;
      for (const frame of held) send(frame);
      held = [];
      state('listening', 'Listening');
    } else if (event.type === 'audio') {
      modelBusy = true;
      lastModelAt = deps.now();
      gate.audio(event.data);
    } else if (event.type === 'heard') {
      // Words transcribed after an unjudged sound ended prove it held words: the held answer is dropped whole, before
      // the new answer's frames can join it. The service transcribes a sound after its end, so words that arrive while
      // it still goes on are the earlier ones.
      if (answer && unclear && !utterance) dropAnswer();
      if (event.text.trim() && judged !== 'skipped') {
        transcribed = true;
        // Words the front has already replied to hold nothing.
        if (judged === 'replied') {
          settleSpeech(true);
        } else {
          modelBusy = true;
          lastModelAt = deps.now();
        }
      }
      heard += event.text;
      deps.ui.line('You', heard, `u${heardId}`);
    } else if (event.type === 'said') {
      modelBusy = true;
      lastModelAt = deps.now();
      gate.words(event.text);
    } else if (event.type === 'interrupted') {
      // While the answer is held, the interrupted one was never heard, and the person's line goes on.
      if (answer) {
        dropAnswer();
        return gate.reset();
      }
      if (telling?.stale) return gate.reset();
      cutResult();
      gate.reset();
      stopPlayback();
      finishTurn();
    } else if (event.type === 'turnComplete') {
      if (telling?.stale) {
        endGate();
        telling.stale = false;
      } else {
        finishTurn();
      }
    } else if (event.type === 'reconnect') {
      socket.close(1000);
    } else if (event.type === 'error') {
      deps.report(new Error(`talk service error: ${JSON.stringify(event.detail)}`));
    }
  }

  async function connect() {
    if (!running) return;
    state('connecting', 'Connecting');
    let setup;
    let url;
    try {
      // The lines still on the phone go first, so the new instruction holds them.
      await Promise.race([outbox.flush(), deps.sleep(2000)]);
      const opened = await talkRequestJson(deps.fetchFn, '/api/voice/talk/trial', {method: 'POST'});
      setup = opened.setup;
      userName = opened.user_name;
      url = deps.relayUrl(opened.url);
    } catch (error) {
      deps.report(error);
      return retry(error.message);
    }
    if (!running) return;
    const ws = deps.openSocket(url);
    socket = ws;
    ws.binaryType = 'arraybuffer';
    ws.onopen = () => ws.send(JSON.stringify(setup));
    ws.onmessage = (message) => {
      if (socket !== ws) return;
      const {frame, events} = talkTrialParse(message.data);
      if (serviceMessage(frame, events)) releaseSpeechHold();
      for (const event of events) onEvent(event);
    };
    ws.onclose = (close) => {
      if (socket !== ws) return;
      socket = null;
      const wasReady = ready;
      ready = false;
      modelBusy = false;
      answer = null;
      unclear = false;
      settleSpeech(true, false);
      // A result still playing when the socket drops is told again.
      telling = null;
      gate.reset();
      finishHeard();
      finishSaid();
      stopPlayback();
      if (close.reason === TALK_TRIAL_REPLACED) {
        stop();
        deps.ended('Talk moved to another page.');
        return;
      }
      // A drop in the middle of an utterance sends it again from its start on the next socket; speech the hold
      // kept goes whole the same way. A socket that never got ready sent nothing, so what is held for it, marks
      // included, stays held.
      if (wasReady) {
        held = speechHold && speechHold.frames.length ? [...speechHold.frames]
          : utterance ? [talkTrialFrames.activityStart(), ...utterance] : [];
        speechHold = null;
      }
      turnOpen = false;
      retry(close.reason || 'the connection dropped');
    };
    ws.onerror = () => {};
  }

  function retry(reason) {
    if (!running) return;
    attempt += 1;
    state('connecting', 'Connecting');
    if (attempt > 2) deps.ui.notice(`Connecting again: ${reason}`);
    deps.sleep(Math.min(250 * 2 ** (attempt - 1), 8000)).then(connect);
  }

  // `recordedAt` is absent from a capture that delivers each block as it is recorded.
  function onChunk(samples, rate, recordedAt = deps.now()) {
    if (!running) return;
    heardTo = recordedAt;
    const audio = talkResample(samples, rate, TALK_MIC_RATE);
    const {event, lead, loudAt} = ears.feed(audio, recordedAt);
    if (event === 'start') {
      // The person speaks over the front: it stops now, without waiting for the service to say so.
      // A result whose audio has not arrived waits for the service's verdict on the sound.
      if (telling?.from !== null) cutResult();
      stopPlayback();
      // An answer of which nothing was heard or shown leaves the person's line open: they are still saying it.
      if (played || said) {
        finishHeard();
        finishSaid();
      }
      // A slow answer may still be owed after the hold ran out with nothing to pass on.
      if (answer || telling || (modelBusy && !played)) {
        // The frames of an owed answer are kept until the service judges whether the sound held words.
        answer ??= [];
        unclear = true;
        unclearUntil = Infinity;
      } else {
        discardAnswer();
      }
      modelBusy = false;
      // The speech the front replied to is over, transcribed or not.
      if (judged === 'replied') waiting = null;
      judged = null;
      utterance = [];
      // A speech cut off by a reset left its quiet behind.
      pause.end();
      send(talkTrialFrames.activityStart());
      for (const chunk of lead) sendSpeech(chunk);
      lastWordsAt = null;
      return;
    }
    if (utterance) sendSpeech(audio);
    if (event === 'end') {
      for (const block of pause.end()) sendAudio(block);
      send(talkTrialFrames.activityEnd());
      utterance = null;
      lastWordsAt = recordedAt;
      waiting ??= replies.waitingAnswers();
      // The ended sound's verdict may still be on its way; quiet that outlasts it proves a noise, which keeps
      // every held frame. With no answer owed before the speech, what arrived during it answers nothing.
      if (unclear) unclearUntil = deps.now() + TALK_TRIAL_UNCLEAR_MS;
      else discardAnswer();
      releaseAt = loudAt + TALK_TRIAL_HOLD_MS;
      played = false;
      // The front now owes an answer; a back result sent before it starts would cut it off.
      modelBusy = true;
      lastModelAt = deps.now();
    }
    release();
    if (!answer) gate.tick();
  }

  function sendSpeech(chunk) {
    for (const block of pause.take(chunk)) sendAudio(block);
  }

  function sendAudio(chunk) {
    const frame = talkTrialFrames.audio(talkFloatToPcm16Base64(chunk));
    utterance.push(frame);
    if (utterance.length > TALK_TRIAL_HELD_FRAMES) utterance.shift();
    send(frame);
  }

  async function tick() {
    if (!running) return;
    if (speechHold && deps.now() >= speechHold.until) releaseSpeechHold();
    release();
    if (!answer) gate.tick();
    const stalled = telling && talkTrialMidSentence(telling.said)
      ? deps.now() - Math.max(lastModelAt, playEnd) > TALK_TRIAL_STALL_MS
      : deps.now() - lastModelAt > TALK_TRIAL_TURN_QUIET_MS;
    if (modelBusy && !frontSpeaking() && stalled) {
      finishTurn();
      waiting = null;
      if (transcribed) {
        settleSpeech(true, false);
        modelBusy = false;
      }
    }
    // The person's line is finished once the quiet before a send has passed, even if the front is still answering.
    const quietSent = !utterance && lastWordsAt !== null && heardUntil(lastWordsAt + TALK_TRIAL_SEND_QUIET_MS);
    if (quietSent) finishHeard();
    outbox.tick(quietSent ? lastWordsAt : null);
    if (!polling && deps.now() - polledAt >= TALK_TRIAL_POLL_MS) {
      polledAt = deps.now();
      polling = true;
      replies.poll().catch(deps.report).finally(() => { polling = false; });
    }
    // A failed look leaves the talk running; the next one tries again.
    if (!looking && deps.now() - lookedAt >= TALK_TRIAL_LOOK_MS) {
      lookedAt = deps.now();
      looking = true;
      talkRequestJson(deps.fetchFn, '/api/voice/talk/trial/look', {method: 'POST'})
        // An answer that arrives after the talk ended draws nothing.
        .then((data) => { if (running) deps.ui.looked(data); })
        .catch(deps.report).finally(() => { looking = false; });
    }
    if (telling?.ended && !frontSpeaking()) {
      const {items} = telling;
      if (telling.dropped || talkTrialStopped(telling)) {
        if (stoppedOnce.has(items[0].index)) told(items.slice(0, 1));
        else stoppedOnce.add(items[0].index);
        for (const item of items) retryForms.set(item.index, telling.dropped ? 'again' : 'rest');
      } else {
        told(items);
      }
      telling = null;
    }
    const result = replies.next(heard.trim() !== '' || outbox.holdsHis());
    const quiet = ready && !utterance && !answer && !modelBusy && !telling && !frontSpeaking()
      && heardUntil(deps.now() - 300);
    if (result && quiet && (!cut.length || deps.now() >= cutUntil)) {
      settleSpeech(false);
      const form = retryForms.get(result.items[0].index) ?? (result.again ? 'again' : 'first');
      send(talkTrialFrames.result(result.items.map((item) => item.text), form, userName));
      for (const item of result.items) replies.handed(item.index);
      telling = {items: result.items, from: null, ended: false, said: '', stale: turnOpen};
      modelBusy = true;
      lastModelAt = deps.now();
    }
    // Sent outside the activity marks, so the service takes it for no one's words and answers nothing.
    if (ready && !utterance && deps.now() - sentAt >= TALK_TRIAL_IDLE_MS) send(talkTrialFrames.silence());
  }

  function stop() {
    running = false;
    ready = false;
    settleSpeech(true, false);
    utterance = null;
    answer = null;
    unclear = false;
    held = [];
    speechHold = null;
    turnOpen = false;
    gate.reset();
    deps.mic.stop();
    stopPlayback();
    finishHeard();
    finishSaid();
    outbox.close();
    if (socket) {
      const ws = socket;
      socket = null;
      ws.close(1000);
    }
  }

  return {
    async start() {
      running = true;
      state('connecting', 'Connecting');
      await deps.mic.start(onChunk);
      connect();
    },
    tick,
    stop,
  };
}
