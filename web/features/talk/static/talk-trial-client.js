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

// `deps`: fetchFn, openSocket(url), relayUrl(path), mic, playback, storage, now(), sleep(ms), random(),
// report(error), ui {showState(key, line), line(speaker, text, id), notice(text), looked(data)}, ended(reason).
function createTalkTrialClient(deps, sessionId) {
  const outbox = createTalkOutbox({...deps, onRefused: (error) => deps.ui.notice(`Not sent: ${error.message}`)},
    sessionId);
  const replies = createTalkReplies(deps, sessionId);
  // The front's audio as {from, to, rms} spans of 100 ms, for the echo gate and for "the front is speaking".
  let spans = [];
  let playEnd = 0;
  const ears = createTalkEars((from, to) => {
    let level = null;
    for (const span of spans) if (span.to > from && span.from < to) level = Math.max(level ?? 0, span.rms);
    return level;
  });
  let socket = null;
  let ready = false;
  let running = false;
  let attempt = 0;
  // Frames waiting for a ready socket, and the frames of the utterance in progress, sent again after a drop.
  let held = [];
  let utterance = null;
  let lastWordsAt = null;
  // The front's answer frames held back from the speaker and the screen, or null while they pass as they arrive. It
  // holds from the start of the person's speech until the quiet after it has lasted until `releaseAt`.
  let answer = null;
  let releaseAt = 0;
  // When the newest microphone block that was taken had been recorded.
  let heardTo = -Infinity;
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
  // The result handed to the front and not yet heard: {index, from, ended}, where `from` is when its audio starts and
  // `ended` says the front's turn is over, so all its audio is in the play queue.
  let telling = null;
  // The index of the result that was cut off early once; its next telling counts however far it gets.
  let cutOnce = null;

  const frontSpeaking = () => deps.now() < playEnd;
  // Whether the microphone's audio up to `time` has been taken. After a busy spell the blocks arrive late, and no
  // decision about quiet is made before they are in.
  const heardUntil = (time) => heardTo >= time || (deps.now() >= time && deps.now() - heardTo > TALK_TRIAL_MIC_STALL_MS);

  function state(key, line) {
    deps.ui.showState(key, line);
  }

  function send(frame) {
    if (ready) return socket.send(frame);
    held.push(frame);
    if (held.length > TALK_TRIAL_HELD_FRAMES) held.shift();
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

  function finishTurn() {
    finishHeard();
    finishSaid();
    modelBusy = false;
    if (telling) telling.ended = true;
  }

  function told() {
    replies.told();
    telling = null;
  }

  // The person spoke while a result was being told. One of which they heard nothing is told again, and one of which
  // they heard less than half is told once more.
  function cutResult() {
    if (!telling) return;
    const {index, from, ended} = telling;
    if (from === null || from > deps.now()) {
      telling = null;
      return;
    }
    const heardHalf = ended && deps.now() - from >= (playEnd - from) / 2;
    if (heardHalf || cutOnce === index) return told();
    cutOnce = index;
    telling = null;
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
      spans.push({from: at, to, rms: talkRms(part)});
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

  // Passes the held answer on once the person has been quiet long enough.
  function release() {
    if (!answer || utterance || !heardUntil(releaseAt)) return;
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
      attempt = 0;
      for (const frame of held) socket.send(frame);
      held = [];
      state('listening', 'Listening');
    } else if (event.type === 'audio') {
      modelBusy = true;
      lastModelAt = deps.now();
      playAudio(event.data);
    } else if (event.type === 'heard') {
      heard += event.text;
      deps.ui.line('You', heard, `u${heardId}`);
    } else if (event.type === 'said') {
      modelBusy = true;
      lastModelAt = deps.now();
      said += event.text;
      deps.ui.line('Talk', said, `t${saidId}`);
    } else if (event.type === 'interrupted') {
      // While the answer is held, the interrupted one was never heard, and the person's line goes on.
      if (answer) {
        answer = [];
        return;
      }
      cutResult();
      stopPlayback();
      finishTurn();
    } else if (event.type === 'turnComplete') {
      finishTurn();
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
      for (const event of talkTrialParse(message.data)) onEvent(event);
    };
    ws.onclose = (close) => {
      if (socket !== ws) return;
      socket = null;
      const wasReady = ready;
      ready = false;
      modelBusy = false;
      answer = null;
      // A result still playing when the socket drops is told again.
      telling = null;
      finishHeard();
      finishSaid();
      stopPlayback();
      if (close.reason === TALK_TRIAL_REPLACED) {
        stop();
        deps.ended('Talk moved to another page.');
        return;
      }
      // A drop in the middle of an utterance sends it again from its start on the next socket.
      // A socket that never got ready sent nothing, so what is held for it, marks included, stays held.
      if (wasReady) held = utterance ? [talkTrialFrames.activityStart(), ...utterance] : [];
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
      cutResult();
      stopPlayback();
      // An answer of which nothing was heard or shown leaves the person's line open: they are still saying it.
      if (played || said) {
        finishHeard();
        finishSaid();
      }
      answer = [];
      modelBusy = false;
      utterance = [];
      send(talkTrialFrames.activityStart());
      for (const chunk of lead) sendAudio(chunk);
      lastWordsAt = null;
      return;
    }
    if (utterance) sendAudio(audio);
    if (event === 'end') {
      send(talkTrialFrames.activityEnd());
      utterance = null;
      lastWordsAt = recordedAt;
      // What arrived during the speech answered nothing the person still waits for.
      answer = [];
      releaseAt = loudAt + TALK_TRIAL_HOLD_MS;
      played = false;
      // The front now owes an answer; a back result sent before it starts would cut it off.
      modelBusy = true;
      lastModelAt = deps.now();
    }
    release();
  }

  function sendAudio(chunk) {
    const frame = talkTrialFrames.audio(talkFloatToPcm16Base64(chunk));
    utterance.push(frame);
    if (utterance.length > TALK_TRIAL_HELD_FRAMES) utterance.shift();
    send(frame);
  }

  async function tick() {
    if (!running) return;
    release();
    if (modelBusy && !frontSpeaking() && deps.now() - lastModelAt > TALK_TRIAL_TURN_QUIET_MS) finishTurn();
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
    if (telling?.ended && !frontSpeaking()) told();
    const result = replies.next();
    const quiet = ready && !utterance && !answer && !modelBusy && !telling && !frontSpeaking()
      && heardUntil(deps.now() - 300);
    if (result && quiet) {
      socket.send(talkTrialFrames.result(result.text));
      telling = {index: result.index, from: null, ended: false};
      modelBusy = true;
      lastModelAt = deps.now();
    }
  }

  function stop() {
    running = false;
    ready = false;
    utterance = null;
    answer = null;
    held = [];
    deps.mic.stop();
    stopPlayback();
    finishHeard();
    finishSaid();
    outbox.flush();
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
