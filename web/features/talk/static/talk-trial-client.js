// The trial talk's controller, with no DOM: the socket to the front through the server's relay, the person's speech
// marked by the ears, the front's audio, the talk's lines to the trial session and the session's marked texts back to the
// front. While it runs it reads the front's page of facts again and sends it when it changed, and has the server follow
// the other sessions. The page hands it the browser's parts.

const TALK_TRIAL_REPLACED = 'a newer talk relay replaced this one';
const TALK_TRIAL_POLL_MS = 1000;
// How often the front's instruction is read again from the server.
const TALK_TRIAL_FACTS_MS = 3000;
// A marked text goes to the front after this much quiet: an answer he waits for, or anything else.
const TALK_TRIAL_ANSWER_QUIET_MS = 1500;
const TALK_TRIAL_NEWS_QUIET_MS = 4000;
// A connection lost this long is sounded, and so is its return: two notes, falling or rising.
const TALK_TRIAL_LOST_MS = 2000;
const TALK_TRIAL_LOST_NOTES = [660, 440];
const TALK_TRIAL_BACK_NOTES = [440, 660];
const TALK_TRIAL_NOTE_MS = 120;
// How often the server is asked to send the trial session what is new in the other sessions.
const TALK_TRIAL_LOOK_MS = 15000;
// The audio kept while no socket is ready.
const TALK_TRIAL_HELD_MS = 60000;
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

// Adds `frame` to `frames`, and drops the oldest ones beyond TALK_TRIAL_HELD_MS of audio.
function talkTrialKeep(frames, frame) {
  // The list carries its total, so a frame costs the same however long the speech is.
  frames.ms ??= frames.reduce((total, kept) => total + talkTrialFrames.audioMs(kept), 0);
  frames.push(frame);
  frames.ms += talkTrialFrames.audioMs(frame);
  while (frames.ms > TALK_TRIAL_HELD_MS) frames.ms -= talkTrialFrames.audioMs(frames.shift());
}

// `deps`: fetchFn, openSocket(url), relayUrl(path), mic, playback, storage, now(), sleep(ms), random(),
// report(error), ui {showState(key, line), line(speaker, text, id), notice(text), looked(data)}, ended(reason).
function createTalkTrialClient(deps, sessionId) {
  const replies = createTalkReplies(deps, sessionId);
  const outbox = createTalkOutbox({...deps, onRefused: (error) => deps.ui.notice(`Not sent: ${error.message}`),
    onSending: replies.sending, onSent: replies.sent}, sessionId);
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
  // This talk's name to the relay, the same over its reconnects.
  const talkName = talkRequestId(deps.random);
  // Says whether the held answer answers words for the front, after another voice spoke.
  const judge = createTalkTrialJudge(deps, talkName, () => release());
  // When the newest utterance ended, for the relay may drop it.
  let endedAt = null;
  // When the utterances ended whose end marks the socket has not taken yet, oldest first.
  const markEnds = [];
  // Whether the front's turns answer words that were judged to be for someone else: until the person speaks again or a
  // text goes to the front, each of them is skipped.
  let skipping = false;
  // The instruction the socket holds: its page of facts, and the recent talk its setup carried, which stays as it was.
  let facts = '';
  let recent = '';
  let factsAt = -Infinity;
  let readingFacts = false;
  // Whether the opening note is still to be decided: once, when the microphone delivers and the service is ready.
  let opening = true;
  let micDelivers = false;
  // Since when a connection that was ready has been lost, and whether that was sounded.
  let lostAt = null;
  let lostSounded = false;
  // Frames waiting for a ready socket, and the frames of the utterance in progress, sent again after a drop.
  let held = [];
  let utterance = null;
  // What the newest utterance's start found, for the relay may drop it: whether an answer was owed, and where the
  // speech before it stood. `droppedSpeech` says the relay dropped the utterance while it still goes on.
  let beforeSpeech = {owed: false, transcribed: false, answered: false};
  let droppedSpeech = false;
  // The connection was lost during a dropped utterance: nothing more of it is sent.
  let silenced = false;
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
  // The marked text handed to the front whose sound has not begun, or null.
  let telling = null;
  // A text whose turn the front ended without a sound waits for him to say something: {index, heard}.
  let unsaid = null;
  // The pieces of his speech the service has transcribed since the talk opened.
  let heardCount = 0;
  // Whether the newest speech held words, and whether the front has replied to or skipped it. A transcript can trail
  // that reply.
  let transcribed = false;
  let answered = false;
  // When the person's speech was last loud.
  let quietFrom = -Infinity;
  // Whether the front's last reply to him skipped his words: he may be talking with someone beside him.
  let aside = false;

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
        speechHold = {until: deps.now() + TALK_TRIAL_FIRST_MSG_MS, frames: [], endOf: markEnds.shift()};
      }
      return;
    }
    talkTrialKeep(held, frame);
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
      || (event.type === 'heard' && !answered));
    turnOpen = opens && !events.some((event) => event.type === 'turnComplete');
    return true;
  }

  function finishHeard() {
    if (heard.trim()) {
      outbox.add(judge.aside() ? 'User?' : 'User', heard);
      judge.line('driver', heard);
      heardId += 1;
    }
    heard = '';
  }

  function finishSaid() {
    if (said.trim()) {
      outbox.add('Voice', said);
      judge.line('talk', said);
      saidId += 1;
    }
    said = '';
  }

  // The front's turn for a marked text is over and nothing of it sounded.
  function missed() {
    if (telling) unsaid = {index: telling.index, heard: heardCount};
    telling = null;
  }

  // Closes the gate's turn. A marked text whose turn the front drops is one it has told him already. A stop gives up
  // every text that waits; words it skips leave them waiting.
  function endGate() {
    const content = gate.hasContent();
    const owed = transcribed && !answered;
    const dropped = gate.end();
    if (telling && dropped) {
      replies.told(telling.index);
      telling = null;
    } else if (dropped === 'stop') {
      replies.drop();
    } else if (dropped === 'skip') {
      aside = true;
    }
    if (dropped || content) answered = true;
  }

  // A turn can be thrown away before it closes, because he speaks on. A stop in it, or in the held `frames` after it,
  // still counts.
  function heedStop(frames) {
    let words = gate.said();
    for (const event of [...frames, {type: 'turnComplete'}]) {
      if (event.type === 'said') words += event.text;
      if (event.type !== 'turnComplete') continue;
      if (talkTrialStops(words)) replies.drop();
      words = '';
    }
  }

  function showSaid(words) {
    answered = true;
    said += words;
    deps.ui.line('Talk', said, `t${saidId}`);
  }

  // Forgets the held answer. A turn whose end goes with it is over for the gate too.
  function discardAnswer() {
    heedStop(answer ?? []);
    if (answer?.some((event) => event.type === 'turnComplete')) gate.reset();
    else gate.mute();
    answer = [];
  }

  function finishTurn() {
    endGate();
    finishHeard();
    finishSaid();
    // A turn that ends before the reply to his words leaves that reply owed.
    modelBusy = transcribed && !answered;
    missed();
  }

  // Queues `samples` of audio at the speaker's rate for the echo gate, and answers when they start.
  function queueSpans(samples) {
    const slice = TALK_OUT_RATE / 10;
    const start = Math.max(deps.now(), playEnd);
    let at = start;
    for (let from = 0; from < samples.length; from += slice) {
      const part = samples.subarray(from, from + slice);
      const to = at + part.length / TALK_OUT_RATE * 1000;
      spans.push({from: at, to, rms: talkPlayedRms(talkRms(part))});
      at = to;
    }
    playEnd = at;
    spans = spans.filter((span) => span.to > deps.now() - TALK_TRIAL_SPAN_KEEP_MS);
    return start;
  }

  function playAudio(data) {
    played = true;
    // Its sound has begun: whatever happens next, the text counts as told.
    if (telling) {
      replies.told(telling.index);
      telling = null;
    }
    queueSpans(talkPcm16Base64ToFloat(data));
    deps.playback.play(data);
  }

  // Two short notes: the connection's sounds.
  function sound(notes) {
    const length = TALK_OUT_RATE * TALK_TRIAL_NOTE_MS / 1000;
    const samples = new Float32Array(length * notes.length);
    notes.forEach((pitch, n) => {
      for (let i = 0; i < length; i++) {
        // The ends fade over 10 ms, so a note does not click.
        const fade = Math.min(1, i / (TALK_OUT_RATE / 100), (length - i) / (TALK_OUT_RATE / 100));
        samples[n * length + i] = 0.2 * fade * Math.sin(2 * Math.PI * pitch * i / TALK_OUT_RATE);
      }
    });
    queueSpans(samples);
    deps.playback.play(talkFloatToPcm16Base64(samples));
  }

  function stopPlayback() {
    deps.playback.stop();
    const now = deps.now();
    spans = spans.filter((span) => span.from < now).map((span) => ({...span, to: Math.min(span.to, now)}));
    playEnd = Math.min(playEnd, now);
  }

  // The service never got the ended sound, so no answer to it is coming: an answer owed before it is still owed.
  function forgetSpeech() {
    unclear = false;
    ({owed: modelBusy, transcribed, answered} = beforeSpeech);
    lastModelAt = deps.now();
  }

  // The relay dropped an utterance. The speech hold runs after an end mark, so with it the ended utterance is meant;
  // without it, the one still going on.
  function dropSpeech() {
    // The service got nothing for a while, so a silence frame is due.
    sentAt = -Infinity;
    if (speechHold) {
      // The speech it holds may have ended too, so the dropped utterance is the one whose mark armed it.
      judge.dropped(speechHold.endOf);
      releaseSpeechHold();
      if (!utterance) forgetSpeech();
    } else if (utterance) {
      droppedSpeech = true;
    } else {
      judge.dropped(endedAt);
      forgetSpeech();
    }
  }

  // New words discard the held frames. The verdict decides which queued answers survive.
  function dropAnswer() {
    discardAnswer();
    judge.discardAudio();
    unclear = false;
    telling = null;
  }

  // Passes the held answer on once the person has been quiet long enough and no sound waits for its verdict. Late
  // microphone blocks can put the end of the hold before the service has had time to judge.
  function release() {
    if (unclear && deps.now() > unclearUntil) unclear = false;
    if (!answer || utterance || unclear || !heardUntil(releaseAt)) return;
    const ruling = judge.ruling(releaseAt, answer.some((event) => event.type !== 'turnComplete'));
    if (ruling === 'wait') return;
    skipping = ruling === 'skip';
    const frames = answer;
    answer = null;
    frames.forEach(onEvent);
    // The rest is what the front's own skip does, without waiting for the end of its turn.
    if (ruling === 'skip') {
      aside = true;
      answered = true;
      finishHeard();
    }
  }

  function onEvent(event) {
    if (answer && (event.type === 'audio' || event.type === 'said' || event.type === 'turnComplete')) {
      lastModelAt = deps.now();
      if (event.type === 'audio') judge.audio();
      answer.push(event);
    } else if (event.type === 'ready') {
      ready = true;
      sentAt = deps.now();
      attempt = 0;
      const speaking = held.length > 0;
      for (const frame of held) send(frame);
      held = [];
      state('listening', 'Listening');
      if (lostSounded) sound(TALK_TRIAL_BACK_NOTES);
      lostAt = null;
      lostSounded = false;
      open(speaking);
    } else if (event.type === 'audio') {
      modelBusy = true;
      lastModelAt = deps.now();
      if (skipping) gate.skip();
      gate.audio(event.data);
    } else if (event.type === 'heard') {
      // Words transcribed after an unjudged sound ended prove it held words: the held answer is dropped whole, before
      // the new answer's frames can join it. The service transcribes a sound after its end, so words that arrive while
      // it still goes on are the earlier ones.
      if (answer && unclear && !utterance) dropAnswer();
      if (event.text.trim()) {
        heardCount += 1;
        transcribed = true;
        // Words the front has already replied to need no second answer.
        if (!answered) {
          aside = false;
          modelBusy = true;
          lastModelAt = deps.now();
        }
      }
      heard += event.text;
      judge.heard(event.text);
      deps.ui.line('You', heard, `u${heardId}`);
    } else if (event.type === 'said') {
      modelBusy = true;
      lastModelAt = deps.now();
      if (skipping) gate.skip();
      gate.words(event.text);
    } else if (event.type === 'interrupted') {
      // While the answer is held, the interrupted one was never heard, and the person's line goes on.
      if (answer) {
        dropAnswer();
        return gate.reset();
      }
      // A text of which nothing sounded goes again.
      telling = null;
      heedStop([]);
      gate.reset();
      stopPlayback();
      finishTurn();
    } else if (event.type === 'turnComplete') {
      finishTurn();
    } else if (event.type === 'dropped') {
      dropSpeech();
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
      judge.enable(opened.judge);
      [facts, recent] = splitInstruction(setup);
      factsAt = deps.now();
      url = deps.relayUrl(opened.url);
      url += `${url.includes('?') ? '&' : '?'}talk=${talkName}`;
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
      // An answer that waits only for its verdict answers him: the connection that carried it is gone.
      const waiting = close.reason !== TALK_TRIAL_REPLACED && !utterance && judge.pending() && !judge.aside()
        ? answer : null;
      answer = null;
      judge.close();
      skipping = false;
      waiting?.forEach(onEvent);
      unclear = false;
      // A text of which nothing sounded goes again.
      telling = null;
      gate.reset();
      finishHeard();
      finishSaid();
      if (!waiting) stopPlayback();
      if (close.reason === TALK_TRIAL_REPLACED) {
        stop();
        deps.ended('Talk moved to another page.');
        return;
      }
      // A drop in the middle of an utterance sends it again from its start on the next socket; speech the hold
      // kept goes whole the same way. A socket that never got ready sent nothing, so what is held for it, marks
      // included, stays held.
      if (wasReady) {
        lostAt = deps.now();
        silenced = Boolean(utterance) && droppedSpeech;
        held = speechHold && speechHold.frames.length ? [...speechHold.frames]
          : utterance && !silenced ? [talkTrialFrames.activityStart(), ...utterance] : [];
        speechHold = null;
        // The answer owed before the speech went with the socket.
        beforeSpeech.owed = false;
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

  // The instruction of a setup or a read, as its page of facts and the recent talk after it.
  function splitInstruction(setup) {
    const text = setup?.setup?.systemInstruction?.parts?.[0]?.text ?? '';
    const at = text.indexOf(TALK_TRIAL_RECENT);
    return at < 0 ? [text.trimEnd(), ''] : [text.slice(0, at).trimEnd(), text.slice(at)];
  }

  // Reads the instruction again and sends it when its page of facts changed, also while someone speaks.
  async function readFacts() {
    const ws = socket;
    const opened = await talkRequestJson(deps.fetchFn, '/api/voice/talk/trial', {method: 'POST'});
    if (socket !== ws || !ready) return;
    const [page] = splitInstruction(opened.setup);
    if (page === facts) return;
    facts = page;
    ws.send(talkTrialFrames.instruction(recent ? `${page}\n\n${recent}` : page));
    sentAt = deps.now();
  }

  // A new talk starts with the front saying that it is there, unless he already speaks. A reconnect or a reload inside
  // the same talk says nothing. `speaking` says speech waited for the socket.
  function open(speaking = false) {
    if (!opening || !ready || !micDelivers) return;
    opening = false;
    if (recent || speaking || utterance || heardCount) return;
    send(talkTrialFrames.opening());
    modelBusy = true;
    lastModelAt = deps.now();
  }

  // `capturedAt` is the block's end as the audio worklet tells it. It is absent from the capture on the page's main
  // thread, which delivers each block as it is recorded.
  function onChunk(samples, rate, capturedAt) {
    if (!running) return;
    const recordedAt = capturedAt ?? deps.now();
    heardTo = recordedAt;
    const audio = talkResample(samples, rate, TALK_MIC_RATE);
    const {event, lead, loudAt, holdMs} = ears.feed(audio, recordedAt, capturedAt !== undefined);
    micDelivers = true;
    if (event === 'start') {
      // The person speaks over the front: it stops now, without waiting for the service to say so.
      stopPlayback();
      // An answer of which nothing was heard or shown leaves the person's line open: they are still saying it.
      if (played || said) {
        finishHeard();
        finishSaid();
      }
      // A slow answer may still be owed after the hold ran out with nothing to pass on.
      const owed = Boolean(answer || telling || (modelBusy && !played));
      skipping = false;
      beforeSpeech = {owed, transcribed, answered};
      judge.start(owed, recordedAt);
      droppedSpeech = false;
      silenced = false;
      if (beforeSpeech.owed) {
        // The frames of an owed answer are kept until the service judges whether the sound held words.
        answer ??= [];
        unclear = true;
        unclearUntil = Infinity;
      } else {
        discardAnswer();
      }
      modelBusy = false;
      transcribed = false;
      answered = false;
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
      if (!silenced) {
        markEnds.push(recordedAt);
        send(talkTrialFrames.activityEnd());
      }
      utterance = null;
      lastWordsAt = recordedAt;
      endedAt = recordedAt;
      quietFrom = loudAt;
      releaseAt = loudAt + holdMs;
      if (droppedSpeech) {
        judge.end(recordedAt);
        judge.dropped(recordedAt);
        releaseSpeechHold();
        if (!beforeSpeech.owed) discardAnswer();
        forgetSpeech();
        release();
        return;
      }
      // The ended sound's verdict may still be on its way; quiet that outlasts it proves a noise, which keeps
      // every held frame. With no answer owed before the speech, what arrived during it answers nothing.
      if (unclear) unclearUntil = deps.now() + TALK_TRIAL_UNCLEAR_MS;
      else discardAnswer();
      judge.end(recordedAt);
      played = false;
      // The front now owes an answer; a back result sent before it starts would cut it off.
      modelBusy = true;
      lastModelAt = deps.now();
    }
    release();
    if (!answer) gate.tick();
    open();
  }

  function sendSpeech(chunk) {
    for (const block of pause.take(chunk)) sendAudio(block);
  }

  function sendAudio(chunk) {
    if (silenced) return;
    const frame = talkTrialFrames.audio(talkFloatToPcm16Base64(chunk));
    talkTrialKeep(utterance, frame);
    send(frame);
  }

  async function tick() {
    if (!running) return;
    if (speechHold && deps.now() >= speechHold.until) releaseSpeechHold();
    release();
    if (!answer) gate.tick();
    if (modelBusy && !frontSpeaking() && deps.now() - lastModelAt > TALK_TRIAL_TURN_QUIET_MS) {
      const timedOut = telling;
      finishTurn();
      if (timedOut) unsaid = null;
      modelBusy = false;
      // An answer still held for a verdict has brought nothing to judge: it must not keep the waiting texts back.
      if (!utterance) judge.close();
    }
    if (lostAt !== null && !lostSounded && deps.now() - lostAt >= TALK_TRIAL_LOST_MS) {
      lostSounded = true;
      sound(TALK_TRIAL_LOST_NOTES);
    }
    // A failed read leaves the socket's instruction; the next one tries again.
    if (ready && !readingFacts && deps.now() - factsAt >= TALK_TRIAL_FACTS_MS) {
      factsAt = deps.now();
      readingFacts = true;
      readFacts().catch(deps.report).finally(() => { readingFacts = false; });
    }
    // The person's line is finished once the quiet before a send has passed, even if the front is still answering.
    const quietSent = !utterance && lastWordsAt !== null && heardUntil(lastWordsAt + TALK_TRIAL_SEND_QUIET_MS);
    // A line that waits for its verdict waits for its mark too.
    if (quietSent && !judge.pending()) finishHeard();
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
    tell();
    // Sent outside the activity marks, so the service takes it for no one's words and answers nothing.
    if (ready && !utterance && deps.now() - sentAt >= TALK_TRIAL_IDLE_MS) send(talkTrialFrames.silence());
  }

  // Hands the front the next marked text: when nobody speaks, he has spoken since the talk opened, and it has been
  // quiet long enough.
  function tell() {
    const next = replies.next();
    if (!next || !heardCount || (unsaid?.index === next.index && unsaid.heard === heardCount)) return;
    if (!ready || utterance || answer || modelBusy || telling || frontSpeaking()) return;
    // After words it skipped, an answer waits as long as other news, so that it does not cut into his talk.
    const quiet = next.him && !aside ? TALK_TRIAL_ANSWER_QUIET_MS : TALK_TRIAL_NEWS_QUIET_MS;
    const until = Math.max(quietFrom, playEnd) + quiet;
    if (deps.now() < until || !heardUntil(until)) return;
    send(talkTrialFrames.result(next.text));
    skipping = false;
    telling = next;
    modelBusy = true;
    lastModelAt = deps.now();
  }

  function stop() {
    running = false;
    ready = false;
    telling = null;
    utterance = null;
    answer = null;
    unclear = false;
    held = [];
    speechHold = null;
    turnOpen = false;
    gate.reset();
    judge.close();
    replies.drop();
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
