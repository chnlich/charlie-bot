// ---------------------------------------------------------------------------
// The talk page's controller and its modules, driven with fakes: a task tree and chat route, a voice endpoint whose live
// socket the test answers frame by frame, a microphone, a speaker, and a clock the test moves. The rows here are the
// automated rows of the approved acceptance table. The model's rows are measured against the real model, not here.
// ---------------------------------------------------------------------------
const assert = require('node:assert/strict');
const test = require('node:test');

const {
  CHIEF, TABLE, stamp, noticeText, settle, json, SPEECH_CHUNK, SILENT_CHUNK, build, started, speaking, speech, ended, utterance, proposal,
  results, CHUNK_SAMPLES, CHUNK_MS, hear,
} = require('./lib/talk_harness');

test('start opens one live session with no press, and the microphone runs', async () => {
  const h = build();
  await started(h);
  assert.equal(h.mic.started, 1);
  assert.equal(h.server.liveCreated.length, 1);
  assert.equal(h.server.liveCreated[0].text, '');
  assert.equal(h.sockets[0].url, 'wss://live.test/interactions/live?auth_token=token-1');
  assert.deepEqual(h.sockets[0].sent[0], {event_type: 'interaction.connect', id: 'live-1'});
  assert.equal(h.wakeLock.acquired, 1);
});

test('start does not wait for the session list: a tree read that never answers still lets the talk start', async () => {
  const h = build();
  h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}];
  h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
  let answerTree = () => {};
  h.server.treeHold = new Promise((resolve) => { answerTree = resolve; });
  const outcome = await Promise.race([
    h.controller.start(CHIEF).then(() => 'started'),
    new Promise((resolve) => setTimeout(() => resolve('waiting'), 50)),
  ]);
  answerTree();
  assert.equal(outcome, 'started');
  await settle();
  assert.equal(h.mic.started, 1);
  assert.equal(h.server.liveCreated.length, 1);
  assert.equal(h.ui.states.at(-1), 'listening');
  await settle();
  assert.deepEqual(h.reports, []);
});

test('the live socket sends binary messages, and the page reads them: the connected frame arrives as an ArrayBuffer', async () => {
  const h = build();
  h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}];
  h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
  await h.controller.start(CHIEF);
  await settle();
  h.sockets[0].open();
  h.sockets[0].emitBinary({event_type: 'interaction.connected', id: 'live-1'});
  await settle();
  assert.equal(h.sockets[0].binaryType, 'arraybuffer');
  assert.equal(h.ui.states.at(-1), 'listening');
});

test('silent model audio plays nothing and does not hold a quiet connection open', async () => {
  const h = build();
  await started(h);
  // Silent model audio keeps arriving through the whole quiet window and past it, a chunk a second: it plays
  // nothing and never counts as activity that holds the connection open.
  for (let t = 0; t < 10000; t += 1000) {
    h.sockets[0].emit({event_type: 'output.audio.append', data: SILENT_CHUNK});
    h.clock.t += 1000 - CHUNK_MS;
    await hear(h, QUIET_CHUNK);
  }
  assert.equal(h.playback.plays, 0, 'silence plays nothing');
  assert.equal(h.sockets[0].closed, true, 'the quiet connection closes after its quiet window');
});

test('a connection with no speech stays open for the quiet window, then closes', async () => {
  const h = build();
  await started(h);
  h.clock.t += 7000;
  await h.controller.tick();
  assert.equal(h.sockets[0].closed, false, 'still inside the eight quiet seconds');
  h.clock.t += 1500;
  await h.controller.tick();
  assert.equal(h.sockets[0].closed, true);
  assert.equal(h.sockets[0].sent.at(-1).event_type, 'interaction.complete');
  assert.equal(h.controller.state().connected, false);
});

test('on a listening connection the model\'s own speech is never played or logged; the page says the exact proposed text', async () => {
  const h = build();
  await started(h);
  const say = () => {
    speaking(h.sockets[0], ['昨晚的测速跑完了，请说对。'], 'm1', 'model');
    h.sockets[0].emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
    ended(h.sockets[0], 'm1');
  };
  say();
  assert.equal(h.playback.plays, 0);
  await proposal(h.sockets[0], '昨晚的测速跑完了没有');
  say();
  assert.deepEqual(h.server.spoken, ['昨晚的测速跑完了没有']);
  assert.equal(h.playback.plays, 1, 'only the page\'s own speech played');
  assert.deepEqual(h.ui.lines, [['Talk', `${TABLE.sentences.lead}昨晚的测速跑完了没有 ${TABLE.sentences.confirm}`]]);
  utterance(h.sockets[0], '对');
  await settle();
  assert.equal(h.server.chatCalls[0].body.content, `昨晚的测速跑完了没有\n${TABLE.sentences.voice}`, 'the lead is not sent');
});

test('speech stops the page\'s speech at once, and a yes said during or after it sends once', async () => {
  const h = build();
  await started(h);
  const long = [1, 2, 3].map(() => new Uint8Array(Buffer.from(SPEECH_CHUNK, 'base64')));
  let release;
  const held = new Promise((resolve) => { release = resolve; });
  h.server.speechReply = async () => {
    const answer = speech(long.slice(0, 1));
    const reader = answer.body.getReader();
    let reads = 0;
    answer.body.getReader = () => ({cancel: async () => {}, read: async () => {
      reads += 1;
      if (reads === 1) return reader.read();
      await held;
      return reads === 2 ? {done: false, value: long[1]} : {done: true};
    }});
    return answer;
  };
  await proposal(h.sockets[0], 'Move it to another machine.');
  assert.equal(h.playback.busy(), true);
  h.mic.feed(false);
  h.mic.feed(true);
  assert.equal(h.playback.busy(), false, 'the speech stops');
  release();
  await settle();
  assert.equal(h.playback.plays, 1, 'its later audio stays silent');
  utterance(h.sockets[0], 'yes');
  await settle();
  utterance(h.sockets[0], 'yes', 'u2');
  await settle();
  assert.equal(h.server.chatCalls.length, 1);
});

test('a yes before the speech begins sends nothing; the speech waits for quiet, and the next yes sends', async () => {
  const h = build();
  await started(h);
  let answer;
  h.server.speechReply = () => new Promise((resolve) => { answer = resolve; });
  await proposal(h.sockets[0], 'Move it to another machine.');
  speaking(h.sockets[0], ['yes'], 'u1');
  h.mic.feed(false);
  h.mic.feed(true);
  answer(speech([new Uint8Array(Buffer.from(SPEECH_CHUNK, 'base64'))]));
  await settle();
  assert.equal(h.playback.plays, 0, 'nothing plays over the person');
  ended(h.sockets[0], 'u1');
  await settle();
  assert.equal(h.server.chatCalls.length, 0);
  h.clock.t += 800;
  h.mic.feed(false);
  assert.equal(h.playback.plays, 1, 'the speech starts once the person is quiet');
  utterance(h.sockets[0], 'yes', 'u2');
  await settle();
  assert.equal(h.server.chatCalls.length, 1);
});

test('a speech that fails, holds no sound or never begins ends the waiting message with the low sound', async () => {
  const replies = [
    async () => json({error: 'the speech service answered 500'}, 502),
    async () => speech([new Uint8Array(960)]),
    () => new Promise(() => {}),
  ];
  for (const reply of replies) {
    const h = build();
    await started(h);
    h.server.speechReply = reply;
    await proposal(h.sockets[0], 'Move it to another machine.');
    h.clock.t += 11000;
    await h.controller.tick();
    await settle();
    assert.equal(h.controller.state().proposal, null);
    assert.equal(h.ui.notice, noticeText(h, 'readbackFailed'));
    assert.deepEqual(h.cues, ['notice']);
    utterance(h.sockets[0], 'yes');
    await settle();
    assert.equal(h.server.chatCalls.length, 0);
  }
});

// Lets the model's time for its call run out, and the page fetch and start the speech of what it proposes itself.
async function noCall(h) {
  h.clock.t += 6500;
  await h.controller.tick();
  await settle();
}

test('words that lead to no call are proposed as their transcript, said back, and sent on a yes', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], ['move the ', 'speed check']);
  h.clock.t += 5000;
  await h.controller.tick();
  assert.deepEqual(h.server.spoken, [], 'the model still has time for its call');
  await noCall(h);
  assert.deepEqual(h.server.spoken, ['move the speed check']);
  utterance(h.sockets[0], 'yes', 'u2');
  await settle();
  assert.equal(h.server.chatCalls[0].body.content.split('\n')[0], 'move the speed check');
  assert.deepEqual(h.cues, ['accepted']);
});

test('a call that arrives after the page proposed the transcript changes nothing, before and after the yes', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], 'move the speed check');
  await noCall(h);
  await proposal(h.sockets[0], 'Move the speed test.', 'late1');
  speaking(h.sockets[0], ['ye', 's'], 'u2');
  await proposal(h.sockets[0], 'Move the speed test.', 'late2');
  ended(h.sockets[0], 'u2');
  await settle();
  await proposal(h.sockets[0], 'Move the speed test.', 'late3');
  assert.deepEqual(h.server.spoken, ['move the speed check']);
  assert.equal(h.server.chatCalls.length, 1);
  assert.equal(h.server.chatCalls[0].body.content.split('\n')[0], 'move the speed check');
  assert.equal(h.controller.state().proposal, null);
  utterance(h.sockets[0], 'ask Priya', 'u3');
  await proposal(h.sockets[0], 'Ask Priya.', 'c3');
  assert.equal(h.controller.state().proposal.text, 'Ask Priya.', 'a call for new words counts again');
});

test('sentences said before any call are all proposed, and a correction with no call is proposed too', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], 'move the speed check');
  h.clock.t += 2000;
  utterance(h.sockets[0], '对', 'u2');
  utterance(h.sockets[0], 'and tell Priya', 'u3');
  await noCall(h);
  assert.deepEqual(h.server.spoken, ['move the speed check and tell Priya']);
  utterance(h.sockets[0], 'no, tell Marcus', 'u4');
  await noCall(h);
  assert.equal(h.controller.state().proposal.text, 'no, tell Marcus');
});

test('words whose transcript ends late keep the connection open until they are proposed', async () => {
  const h = build();
  await started(h);
  h.clock.t += 3000;
  utterance(h.sockets[0], 'move the speed check');
  h.clock.t += 5500;
  await h.controller.tick();
  await noCall(h);
  assert.deepEqual(h.server.spoken, ['move the speed check']);
});

test('a reply that arrives waits for words with no call, and a restart close says they were not sent', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: false, parent: null}]);
  utterance(h.sockets[0], 'move the speed check');
  h.server.rows[1].has_unread = true;
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  h.clock.t += 2000;
  await h.controller.tick();
  await settle();
  assert.equal(h.sockets.length, 1, 'no reading takes the connection from the words');
  h.sockets[0].close(1012);
  await settle();
  assert.equal(h.ui.notice, noticeText(h, 'notSent'));
});

test('an approval word in a transcript is refused, and a late call after it changes nothing', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], 'take off now');
  await noCall(h);
  assert.deepEqual([h.cues, h.ui.notice], [['notice'], noticeText(h, 'refused')]);
  await proposal(h.sockets[0], 'Leave now.');
  assert.equal(h.controller.state().proposal, null);
  assert.deepEqual(h.server.spoken, []);
});

test('a refusal before the transcript ends keeps its notice and its one sound', async () => {
  const h = build();
  await started(h);
  speaking(h.sockets[0], ['take off'], 'u1');
  await proposal(h.sockets[0], 'Take off.');
  ended(h.sockets[0], 'u1');
  await noCall(h);
  assert.deepEqual([h.cues, h.ui.notice], [['notice'], noticeText(h, 'refused')]);
  assert.deepEqual(h.server.spoken, []);
});

test('a yes alone proposes nothing, and words with nothing usable are reported as not taken', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], '对');
  await noCall(h);
  assert.deepEqual(h.server.spoken, []);
  utterance(h.sockets[0], '……', 'u2');
  await noCall(h);
  assert.equal(h.ui.notice, noticeText(h, 'nothingTaken'));
  assert.deepEqual(h.server.spoken, []);
});

test('a proposal is not sent before the yes, and the model cannot send it', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move the speed check to another machine.');
  await settle();
  assert.equal(h.server.chatCalls.length, 0);
  assert.equal(h.controller.state().proposal.text, 'Move the speed check to another machine.');
  assert.deepEqual(results(h.sockets[0]), [{status: 'waiting for the person to say yes'}]);
});

test('a yes sends the said-back text once to the chief, with the page sentences, and the accepted sound waits for the server', async () => {
  const h = build();
  await started(h);
  let release;
  h.server.chatReply = () =>
    new Promise((resolve) => {
      release = () => resolve(json({}));
    });
  await proposal(h.sockets[0], 'Move the speed check to another machine.');
  await settle();
  utterance(h.sockets[0], '对。');
  await settle();
  assert.equal(h.server.chatCalls.length, 1);
  assert.equal(h.server.chatCalls[0].session, CHIEF, 'the text goes to the chief session');
  const sent = h.server.chatCalls[0].body;
  assert.equal(sent.input_mode, 'voice');
  assert.equal(sent.request_id.length, 16);
  const lines = sent.content.split('\n');
  assert.equal(lines[0], 'Move the speed check to another machine.');
  assert.ok(lines[1].startsWith(TABLE.sentences.voice));
  assert.equal(lines.length, 2, 'no reply was read, so the reply sentence is left out');
  assert.ok(!h.cues.includes('accepted'), 'the accepted sound waits for the server');
  release();
  await settle();
  assert.ok(h.cues.includes('accepted'));
  assert.equal(h.controller.state().proposal, null);
});

test('a yes is judged on the whole utterance, once it has ended', async () => {
  const cases = [
    [['对'], 1], [['对', '，', '先别发'], 0], [['对,', ' 先', ' 别发'], 0], [['对', '不起'], 0], [['yes', ' but not now'], 0],
    [['不', ' 对'], 0],
  ];
  for (const [pieces, sends] of cases) {
    const h = build();
    await started(h);
    await proposal(h.sockets[0], 'Move it to another machine.');
    await settle();
    speaking(h.sockets[0], pieces);
    await settle();
    assert.equal(h.server.chatCalls.length, 0, `nothing is sent before the stop of ${JSON.stringify(pieces)}`);
    ended(h.sockets[0]);
    await settle();
    assert.equal(h.server.chatCalls.length, sends, JSON.stringify(pieces));
  }
});

test('an utterance that started before the proposal neither confirms nor ends it', async () => {
  for (const said of ['对', '帮我把测速挪到别的机器上']) {
    const h = build();
    await started(h);
    speaking(h.sockets[0], [said], 'u1');
    await proposal(h.sockets[0], 'Move it to another machine.');
    ended(h.sockets[0], 'u1');
    await settle();
    assert.equal(h.server.chatCalls.length, 0);
    assert.equal(h.ui.states.at(-1), 'waiting');
    utterance(h.sockets[0], '对', 'u2');
    await settle();
    assert.equal(h.server.chatCalls.length, 1);
  }
});

test('an utterance is one line of the log and of the next connection context, though the model starts in between',
  async () => {
    const h = build();
    await started(h);
    speaking(h.sockets[0], ['帮我', ' 看', ' 一下'], 'u1');
    speaking(h.sockets[0], ['好的', '。'], 'm1', 'model');
    h.sockets[0].emit({event_type: 'output.transcript.delta', transcript_id: 'u1', transcription_type: 'final',
      text: ' 昨晚的'});
    ended(h.sockets[0], 'u1');
    ended(h.sockets[0], 'm1');
    assert.deepEqual(h.ui.lines, [['You', '帮我 看 一下 昨晚的']]);
    h.sockets[0].close(1012);
    await h.controller.retry();
    await settle();
    assert.equal(h.server.liveCreated[1].context, 'You: 帮我 看 一下 昨晚的');
  });

test('a connection that never answers counts as dropped, and the next try waits for the retry delay', async () => {
  const h = build();
  h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}];
  h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
  await h.controller.start(CHIEF);
  await settle();
  h.sockets[0].open();
  h.clock.t += 9000;
  h.controller.tick();
  assert.equal(h.sockets[0].closed, false, 'a slow answer is still awaited');
  h.clock.t += 2000;
  h.controller.tick();
  await settle();
  assert.equal(h.sockets[0].closed, true);
  assert.ok(h.ui.notice.includes(noticeText(h, 'connectionDropped')));
  assert.ok(h.cues.includes('notice'));
  assert.equal(h.ui.states.at(-1), 'offline');
  h.mic.feed(false);
  h.mic.feed(true);
  await settle();
  assert.equal(h.sockets.length, 1, 'no new try before the delay has passed');
  h.clock.t += 60000;
  await h.controller.retry();
  await settle();
  assert.equal(h.sockets.length, 2);
});

test('a second yes after the send sends nothing more', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move it to another machine.');
  await settle();
  utterance(h.sockets[0], '对', 'u1');
  await settle();
  utterance(h.sockets[0], '对', 'u2');
  await settle();
  assert.equal(h.server.chatCalls.length, 1);
});

test('words about a session outside the chief tree go once to the chief, which routes them; the page sends them nowhere else', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: false, parent: null}]);
  await proposal(h.sockets[0], "Rerun last night's speed check on another machine.");
  await settle();
  utterance(h.sockets[0], '对', 'u1');
  await settle();
  assert.deepEqual(
    h.server.chatCalls.map((call) => call.session),
    [CHIEF],
    'the one message goes to the chief, and no session outside its tree is sent to'
  );
  assert.equal(
    h.server.chatCalls[0].body.content.split('\n')[0],
    "Rerun last night's speed check on another machine.",
    'the words about that session reach the chief unchanged'
  );
});

test('an approval word never reaches the chief, whatever the model proposes and whatever the yes', async () => {
  const h = build();
  await started(h);
  const texts = ['起飞吧', '按推荐', 'take off now', 'Please go with the recommended option'];
  for (const [i, text] of texts.entries()) {
    await proposal(h.sockets[0], text, `c${i}`);
    await settle();
    utterance(h.sockets[0], '对', `u${i}`);
    await settle();
  }
  assert.equal(h.server.chatCalls.length, 0);
  assert.ok(h.ui.notices.some((line) => line.includes(noticeText(h, 'refused'))));
  assert.equal(h.ui.states.at(-1), 'refused');
  const refused = results(h.sockets[0]).filter((result) => result.status === 'refused');
  assert.equal(refused.length, texts.length);
});

test('the approval match ignores case, spaces and punctuation', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'T-A-K E  O F F!');
  await settle();
  utterance(h.sockets[0], '对');
  await settle();
  assert.equal(h.server.chatCalls.length, 0);
});

test('a new reply is read within five seconds of its arrival, at the next poll of the task tree', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: false, parent: null}]);
  await h.controller.tick();
  await settle();
  h.clock.t += 100;
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'A new reply.'}]);
  h.server.rows[1].has_unread = true;
  const arrivedAt = h.clock.t;
  let openedAt = null;
  for (let step = 0; step < 20 && openedAt === null; step++) {
    await h.controller.tick();
    await settle();
    if (h.server.liveCreated.some((body) => body.text)) openedAt = h.clock.t;
    else h.clock.t += 500;
  }
  assert.notEqual(openedAt, null, 'the reply opened a session');
  assert.ok(openedAt - arrivedAt <= 5000, `read after ${openedAt - arrivedAt} ms`);
  const reading = h.server.liveCreated.find((body) => body.text);
  assert.equal(reading.text, 'Speed check: A new reply.');
});

test('a reply that arrives while the person is speaking waits until he is quiet', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'A new reply.'}]);
  // The first chunk only sets the noise floor, so a quiet chunk comes before the speech.
  h.mic.feed(false);
  h.mic.feed(true);
  await h.controller.tick();
  await settle();
  assert.equal(h.server.liveCreated.some((body) => body.text), false, 'no reading while he speaks');
  h.clock.t += 2000;
  h.mic.feed(false);
  await h.controller.tick();
  await settle();
  assert.equal(h.server.liveCreated.some((body) => body.text), true);
});

test('a reply that arrives during a reading is spoken before its session is marked read', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  const first = h.sockets.at(-1);
  first.open();
  first.emit({event_type: 'interaction.connected', id: 'live-2'});
  first.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  h.server.events.get('speed').push({event_index: 8, role: 'web_reply', content: 'Second.'});
  h.clock.t += 2000;
  h.playback.finish();
  await h.controller.tick();
  await settle();
  assert.deepEqual(h.server.reads, [], 'the session is not marked read while its newer reply waits');
  await h.controller.tick();
  await settle();
  const second = h.sockets.at(-1);
  second.open();
  second.emit({event_type: 'interaction.connected', id: 'live-3'});
  second.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  h.clock.t += 2000;
  h.playback.finish();
  await h.controller.tick();
  await settle();
  assert.deepEqual(h.server.reads, ['speed'], 'read once both replies were spoken');
});

test('a skipped reply leaves its session unread', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  const reading = h.sockets.at(-1);
  reading.open();
  reading.emit({event_type: 'interaction.connected', id: 'live-2'});
  utterance(reading, '跳过');
  await settle();
  h.clock.t += 5000;
  await h.controller.tick();
  await settle();
  assert.deepEqual(h.server.reads, [], 'the skipped session stays unread');
  assert.equal(h.server.liveCreated.filter((body) => body.text).length, 1, 'the skipped reply is not read again');
});

test('a reply whose audio does not start within fifteen seconds is read again once, and its session stays unread', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  const reading = h.sockets.at(-1);
  reading.open();
  reading.emit({event_type: 'interaction.connected', id: 'live-2'});
  h.clock.t += 15500;
  await h.controller.tick();
  await settle();
  assert.equal(reading.closed, true);
  assert.deepEqual(h.server.reads, []);
  assert.equal(h.controller.state().queued, 1, 'the reply without audio is queued for one more reading');
});

test('a connection that opens after four seconds still gets the words said meanwhile, from the first frame, in order',
  async () => {
    const h = build();
    await h.controller.start(CHIEF);
    await settle();
    for (let i = 0; i < 40; i++) {
      h.clock.t += CHUNK_MS;
      // Each chunk is louder than the one before, by 6 dB and more within a second, so it is not steady noise.
      h.mic.onChunk(new Float32Array(CHUNK_SAMPLES).fill(i ? 0.01 * 1.1 ** i : 0), 16000);
    }
    h.sockets[0].open();
    h.sockets[0].emit({event_type: 'interaction.connected', id: 'live-1'});
    const levels = h.sockets[0].sent.filter((frame) => frame.event_type === 'input.audio.append')
      .map((frame) => Buffer.from(frame.data, 'base64').readInt16LE(0));
    assert.equal(levels.length, 40);
    // The first chunk is silence; the 30 loud ones after it are the words.
    const words = levels.slice(1, 31);
    assert.ok(words.every((level, i) => level > (i ? words[i - 1] : 0)), words.join(' '));
  });

test('the eight quiet seconds of a waiting message count from the end of its speech, though the model says nothing',
  async () => {
    for (const yes of [true, false]) {
      const h = build();
      await started(h);
      await proposal(h.sockets[0], 'Move it to another machine.');
      assert.equal(h.playback.plays, 1, 'the page speaks the message');
      for (let t = 0; t < 12000; t += 500) {
        h.clock.t += 500;
        await h.controller.tick();
      }
      h.playback.finish();
      h.clock.t += 7000;
      await h.controller.tick();
      assert.equal(h.sockets[0].closed, false, 'still inside the eight seconds after the speech');
      if (yes) {
        utterance(h.sockets[0], 'yes');
        await settle();
        assert.equal(h.server.chatCalls.length, 1);
      } else {
        h.clock.t += 1500;
        await h.controller.tick();
        assert.equal(h.sockets[0].closed, true);
        assert.equal(h.ui.notice, noticeText(h, 'notSent'));
        assert.deepEqual(h.cues, ['notice']);
      }
    }
  });

test('speech reopens a quiet connection, and the chunks kept while it was down are sent first', async () => {
  const h = build();
  await started(h);
  h.clock.t += 8500;
  await h.controller.tick();
  assert.equal(h.sockets[0].closed, true);
  h.mic.feed(false);
  h.mic.feed(false);
  h.mic.feed(true);
  await settle();
  assert.equal(h.sockets.length, 2, 'speech opens a new connection');
  h.sockets[1].open();
  h.sockets[1].emit({event_type: 'interaction.connected', id: 'live-2'});
  await settle();
  const audio = h.sockets[1].sent.filter((frame) => frame.event_type === 'input.audio.append');
  assert.equal(audio.length, 3, 'the three chunks from before the reconnect are sent first');
});

test('a hidden page stops the microphone and the socket, and returning listens again and says it had stopped', async () => {
  const h = build();
  await started(h);
  h.controller.pause();
  assert.equal(h.mic.stopped, 1);
  assert.equal(h.sockets[0].closed, true);
  await h.controller.resume();
  await settle();
  assert.equal(h.mic.started, 2);
  assert.ok(h.ui.notices.some((line) => line.includes(noticeText(h, 'resumed'))));
});

test('a microphone the browser refuses ends the start false: no talk runs, and the notice names the block and the fix', async () => {
  const h = build();
  const denied = new Error('Permission denied by the user');
  denied.name = 'NotAllowedError';
  h.mic.start = async () => { throw denied; };
  assert.equal(await h.controller.start(CHIEF), false);
  assert.equal(h.controller.state().mode, 'idle');
  assert.equal(h.mic.started, 0, 'the refused microphone never ran');
  assert.equal(h.wakeLock.acquired, 1);
  assert.equal(h.wakeLock.released, 1, 'the wake lock the start took is given back');
  assert.ok(h.ui.notices.some((line) => line.includes(noticeText(h, 'micBlocked'))),
    'the notice is the blocked-microphone line, not a raw error');
  assert.equal(h.server.liveCreated.length, 0, 'no live session opened for a talk that never listened');
});

test('a microphone that fails for another reason reports its own notice', async () => {
  const h = build();
  h.mic.start = async () => { throw new Error('device gone'); };
  assert.equal(await h.controller.start(CHIEF), false);
  assert.equal(h.controller.state().mode, 'idle');
  assert.ok(h.ui.notices.some((line) => line.includes(noticeText(h, 'micFailed'))));
});

test('a pause during the microphone wait owns the state: the late answer closes the microphone and starts nothing', async () => {
  const h = build();
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  h.mic.start = (onChunk) => {
    h.mic.started += 1;
    h.mic.onChunk = onChunk;
    return gate;
  };
  const pending = h.controller.start(CHIEF);
  await settle();
  h.controller.pause();
  release();
  assert.equal(await pending, null);
  assert.equal(h.controller.state().mode, 'paused');
  assert.equal(h.mic.stopped, 2, 'the pause stopped once, and the late microphone answer stops again');
  assert.equal(h.sockets.length, 0, 'no live session opened');
});

test('an end during the microphone wait owns the state the same way', async () => {
  const h = build();
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  h.mic.start = (onChunk) => {
    h.mic.started += 1;
    h.mic.onChunk = onChunk;
    return gate;
  };
  const pending = h.controller.start(CHIEF);
  await settle();
  h.controller.stop();
  release();
  assert.equal(await pending, null);
  assert.equal(h.controller.state().mode, 'idle');
  assert.equal(h.mic.stopped, 2, 'the end stopped once, and the late microphone answer stops again');
  assert.equal(h.sockets.length, 0);
});

test('a yes during thirty seconds of lost network sends once, under one request id, after the network returns', async () => {
  const h = build();
  await started(h);
  h.server.chatReply = async () => {
    if (h.clock.t < 100000 + 30000) throw new TypeError('network down');
    return json({});
  };
  await proposal(h.sockets[0], 'Move it to another machine.');
  await settle();
  utterance(h.sockets[0], '对');
  await settle();
  const ids = new Set(h.server.chatCalls.map((call) => call.body.request_id));
  assert.equal(ids.size, 1, 'every attempt carries one request id');
  assert.ok(h.server.chatCalls.length > 1, 'the page retried while the network was down');
  assert.equal(h.cues.filter((kind) => kind === 'accepted').length, 1, 'one accepted sound');
  assert.ok(h.ui.notices.some((line) => line.includes(noticeText(h, 'sendRetry'))));
  assert.equal(h.controller.state().proposal, null);
});

test('a failed live session shows a notice, and speech opens it again only after the retry delay', async () => {
  const h = build();
  h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}];
  h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
  h.server.voiceFailure = 502;
  await h.controller.start(CHIEF);
  await settle();
  assert.equal(h.sockets.length, 0);
  assert.ok(h.ui.notices.some((line) => line.includes(noticeText(h, 'tokenFailed'))));
  assert.equal(h.reports.length, 1);
  h.server.voiceFailure = null;
  h.mic.feed(true);
  await settle();
  assert.equal(h.sockets.length, 0, 'no retry before the delay');
  h.clock.t += 1000;
  h.mic.feed(false);
  h.mic.feed(true);
  await settle();
  assert.equal(h.sockets.length, 1, 'the retry opens the session');
});

test('an end takes the retry promise off the screen', async () => {
  const h = build();
  h.server.voiceFailure = 502;
  await h.controller.start(CHIEF);
  await settle();
  assert.ok(h.ui.notice.includes('Retrying.'));
  h.controller.stop();
  assert.equal(h.ui.notice, null);
});

test('a stored message the server has not taken is put to the person, and a yes sends it under its stored request id', async () => {
  const stored = JSON.stringify([{request_id: 'abcdef0123456789', content: `Move it to another machine.\n${TABLE.sentences.voice}`}]);
  const h = build({storeItems: {[`charliebot-pending-send-${CHIEF}`]: stored}});
  await started(h);
  assert.equal(h.controller.state().proposal.requestId, 'abcdef0123456789');
  assert.deepEqual(h.server.spoken, ['Move it to another machine.'], 'the stored message is said back');
  h.sockets[0].close(1012);
  await h.controller.retry();
  await settle();
  h.sockets[1].open();
  h.sockets[1].emit({event_type: 'interaction.connected', id: 'live-2'});
  await settle();
  assert.equal(h.server.spoken.length, 2, 'it is said back again on the next connection');
  utterance(h.sockets[1], '对');
  await settle();
  assert.equal(h.server.chatCalls.length, 1);
  assert.equal(h.server.chatCalls[0].body.request_id, 'abcdef0123456789');
  assert.equal(h.server.chatCalls[0].body.content, `Move it to another machine.\n${TABLE.sentences.voice}`);
  assert.equal(h.context.readPendingSends(CHIEF).length, 0, 'the stored message leaves the phone once taken');
});

test('a token failure ends a restored proposal, and the retry says the stored message back', async () => {
  const stored = JSON.stringify([{request_id: 'abcdef0123456789', content: `Move it to another machine.\n${TABLE.sentences.voice}`}]);
  const h = build({storeItems: {[`charliebot-pending-send-${CHIEF}`]: stored}});
  h.server.rows = [{id: CHIEF, name: 'Chief', task_state: 'open', has_unread: false, parent: null}];
  h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start'}]);
  h.server.voiceFailure = 502;
  await h.controller.start(CHIEF);
  await settle();
  assert.equal(h.controller.state().proposal, null, 'a connection that never opened leaves no proposal waiting');
  h.server.voiceFailure = null;
  h.clock.t += 60000;
  h.mic.feed(false);
  h.mic.feed(true);
  await settle();
  assert.equal(h.server.liveCreated.length, 1, 'the retry opens one session');
  h.sockets[0].open();
  h.sockets[0].emit({event_type: 'interaction.connected', id: 'live-1'});
  await settle();
  assert.deepEqual(h.server.spoken, ['Move it to another machine.'], 'the retry says the stored message back');
});

test('the session list follows every cursor, lists the children of each open session, and leaves closed sessions out', async () => {
  const h = build();
  h.server.rows = [
    {id: 'a', name: 'A', task_state: 'open', has_unread: false, parent: null},
    {id: 'b', name: 'B', task_state: 'open', has_unread: false, parent: null},
    {id: 'c', name: 'C', task_state: 'closed', has_unread: false, parent: null},
    {id: 'd', name: 'D', task_state: 'open', has_unread: false, parent: null},
    {id: 'b1', name: 'B1', task_state: 'open', has_unread: false, parent: 'b'},
    {id: 'b2', name: 'B2', task_state: 'closed', has_unread: false, parent: 'b'},
    {id: 'b3', name: 'B3', task_state: 'open', has_unread: false, parent: 'b'},
  ];
  const rows = await h.context.talkOpenSessions(h.server.fetchFn);
  assert.deepEqual(Array.from(rows, (row) => row.id).sort(), ['a', 'b', 'b1', 'b3', 'd']);
});

test('a long history is read back only to the baseline, in arrival order, across pages', async () => {
  const h = build();
  const history = [];
  for (let i = 0; i < 100; i++) history.push({event_index: i, role: 'web_reply', content: `r${i}`});
  h.server.events.set('long', history);
  const fresh = await h.context.talkMessagesAfter(h.server.fetchFn, 'long', 40);
  assert.equal(fresh.length, 59);
  assert.equal(fresh[0].event_index, 41);
  assert.equal(fresh.at(-1).event_index, 99);
});

test('the message the page composes names the last read session, and leaves that sentence out when nothing was read', async () => {
  const h = build();
  assert.equal(h.context.composeChiefMessage('x', null, TABLE).split('\n').length, 2);
  const withReply = h.context.composeChiefMessage('x', 'Speed check', TABLE).split('\n');
  assert.equal(withReply.length, 3);
  assert.equal(withReply[2], TABLE.sentences.reply.replace('{name}', 'Speed check'));
});

test('replies that arrive in one poll are read in the order they arrived, not in tree order', async () => {
  const h = build();
  await started(h, [
    {id: 'first-row', name: 'First row', task_state: 'open', has_unread: true, parent: null},
    {id: 'second-row', name: 'Second row', task_state: 'open', has_unread: true, parent: null},
  ]);
  h.server.events.set('first-row', [{event_index: 4, role: 'web_reply', content: 'Later.', timestamp: stamp(40)}]);
  h.server.events.set('second-row', [{event_index: 2, role: 'web_reply', content: 'Earlier.', timestamp: stamp(20)}]);
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  const reading = h.server.liveCreated.find((body) => body.text);
  assert.equal(reading.text, 'Second row: Earlier.', 'the reply that arrived first is read first');
});

test('a stored text with an approval word is refused at the send gate and never reaches the chief', async () => {
  const stored = JSON.stringify([{request_id: 'abcdef0123456789', content: 'Take off now.'}]);
  const h = build({storeItems: {[`charliebot-pending-send-${CHIEF}`]: stored}});
  await started(h);
  utterance(h.sockets[0], '对');
  await settle();
  assert.equal(h.server.chatCalls.length, 0);
  assert.equal(h.ui.states.at(-1), 'refused');
});

// A call replaces the waiting proposal, so a refused or empty call leaves none, and a yes sends nothing.
test('an empty call after a proposal leaves no proposal waiting: a yes sends nothing', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move the speed check to another machine.', 'c1');
  await settle();
  await proposal(h.sockets[0], '   ', 'c2');
  await settle();
  assert.equal(h.controller.state().proposal, null);
  utterance(h.sockets[0], '对', 'u1');
  await settle();
  assert.equal(h.server.chatCalls.length, 0, 'the earlier text is not sent');
});

test('a refused call after a proposal leaves no proposal waiting: a yes sends nothing', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move the speed check to another machine.', 'c1');
  await settle();
  await proposal(h.sockets[0], 'Take off now.', 'c2');
  await settle();
  utterance(h.sockets[0], '对', 'u1');
  await settle();
  assert.equal(h.server.chatCalls.length, 0, 'the earlier text is not sent');
  assert.equal(h.ui.states.at(-1), 'refused');
});

test('a yes after the person moves to another subject sends nothing', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move the speed check to another machine.', 'c1');
  await settle();
  utterance(h.sockets[0], '我们说点别的', 'u1');
  await settle();
  utterance(h.sockets[0], '对', 'u2');
  await settle();
  assert.equal(h.server.chatCalls.length, 0, 'the proposal ended with the other subject');
});

test('a waiting proposal ends when its connection closes without a yes', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move it to another machine.', 'c1');
  await settle();
  h.sockets[0].close();
  await settle();
  assert.equal(h.controller.state().proposal, null);
  assert.ok(h.ui.notice.includes(noticeText(h, 'notSent')), 'the page says the words were not sent');
  h.mic.feed(true);
  await settle();
  const reopened = h.sockets.at(-1);
  reopened.open();
  reopened.emit({event_type: 'interaction.connected', id: 'live-2'});
  await settle();
  utterance(reopened, '对', 'u1');
  await settle();
  assert.equal(h.server.chatCalls.length, 0, 'a yes on the new connection sends nothing');
});

// The quiet close is the one that left the waiting label on the screen: the proposal went, the label stayed, and the
// driver got no sign that a later yes would send nothing.
test('a quiet close drops the waiting label, says it was not sent once, and a later yes sends nothing', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move it to another machine.', 'c1');
  await settle();
  assert.equal(h.ui.states.at(-1), 'waiting');
  const cuesBefore = h.cues.length;
  h.playback.finish();
  h.clock.t += 9000;
  await h.controller.tick();
  await settle();
  assert.equal(h.sockets[0].closed, true, 'the quiet connection closed');
  assert.equal(h.ui.states.at(-1), 'listening', 'the waiting label goes with the proposal');
  assert.equal(h.ui.notice, noticeText(h, 'notSent'));
  assert.deepEqual(h.cues.slice(cuesBefore), ['notice'], 'one sound marks it');
  h.mic.feed(true);
  await settle();
  const reopened = h.sockets.at(-1);
  reopened.open();
  reopened.emit({event_type: 'interaction.connected', id: 'live-2'});
  await settle();
  utterance(reopened, '对', 'u1');
  await settle();
  assert.equal(h.server.chatCalls.length, 0, 'a yes after the quiet close sends nothing');
});

test('a waiting proposal ends when the page is hidden, and a yes after returning sends nothing', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move it to another machine.', 'c1');
  await settle();
  h.controller.pause();
  await h.controller.resume();
  await settle();
  assert.ok(h.ui.notice.includes(noticeText(h, 'notSent')), 'the return says the words were not sent');
  utterance(h.sockets.at(-1), '对', 'u1');
  await settle();
  assert.equal(h.server.chatCalls.length, 0);
});

test('a reload keeps no unconfirmed proposal: a yes after the page starts again sends nothing', async () => {
  const h = build();
  await started(h);
  await proposal(h.sockets[0], 'Move it to another machine.', 'c1');
  await settle();
  h.controller.stop();
  await h.controller.start(CHIEF);
  await settle();
  utterance(h.sockets.at(-1), '对', 'u1');
  await settle();
  assert.equal(h.server.chatCalls.length, 0);
});

const LOUD_CHUNK = new Float32Array(CHUNK_SAMPLES).fill(0.5);
const QUIET_CHUNK = new Float32Array(CHUNK_SAMPLES);

// Quiet microphone audio for `ms` milliseconds: the page's clock runs, and each connection it opens is answered.
// The page's timers read the clock, so a `step` above the chunk length covers the same time with fewer chunks.
async function quietFor(h, ms, step = CHUNK_MS) {
  for (let t = 0; t < ms; t += step) {
    h.clock.t += step - CHUNK_MS;
    await hear(h, QUIET_CHUNK);
  }
}

// Speech that cuts a reply off leaves it unread, and it is read again once, from its beginning, after the exchange.
test('speech that cuts a reply off leaves it unread, and it is read again once from its beginning', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  await quietFor(h, 1000);
  const reading = h.sockets.at(-1);
  reading.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  await hear(h, LOUD_CHUNK);
  assert.equal(reading.closed, true, 'the cut reading closes');
  assert.deepEqual(h.server.reads, [], 'the cut reply leaves its session unread');
  assert.equal(h.controller.state().queued, 1, 'the cut reply waits for its second reading');
  utterance(h.sockets.at(-1), '对', 'u1');
  await quietFor(h, 3000);
  const again = h.server.liveCreated.filter((body) => body.text === 'Speed check: First.');
  assert.equal(again.length, 2, 'the reply is read again, from its beginning');
  const second = h.sockets.at(-1);
  second.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  // The speaker plays the reply out before the reading counts as done.
  h.playback.finish();
  await quietFor(h, 1700);
  assert.deepEqual(h.server.reads, ['speed'], 'marked read once it was read to its end');
});

test('a reply cut off a second time stays unread, and the page reads on to the next reply', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [
    {event_index: 6, role: 'web_reply', content: 'First.', timestamp: stamp(20)},
    {event_index: 8, role: 'web_reply', content: 'Second.', timestamp: stamp(30)},
  ]);
  await quietFor(h, 1000, 500);
  for (let cut = 0; cut < 2; cut++) {
    h.sockets.at(-1).emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
    await hear(h, LOUD_CHUNK);
    await quietFor(h, 3000, 500);
  }
  const texts = h.server.liveCreated.map((body) => body.text);
  assert.equal(texts.filter((text) => text === 'Speed check: First.').length, 2, 'read twice, then left');
  assert.ok(texts.includes('Speed check: Second.'), 'the page reads on');
  assert.deepEqual(h.server.reads, [], 'the session stays unread while a reply is left');
});

// A reply left unread keeps its session unread, but the session's later replies are still read: the page reads on.
test('a reply left unread does not stop the session\'s later replies from being read', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.', timestamp: stamp(20)}]);
  await quietFor(h, 1000, 500);
  for (let cut = 0; cut < 2; cut++) {
    h.sockets.at(-1).emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
    await hear(h, LOUD_CHUNK);
    await quietFor(h, 3000, 500);
  }
  h.server.events.set('speed', [
    {event_index: 6, role: 'web_reply', content: 'First.', timestamp: stamp(20)},
    {event_index: 8, role: 'web_reply', content: 'Later.', timestamp: stamp(40)},
  ]);
  await quietFor(h, 2000, 500);
  const texts = h.server.liveCreated.map((body) => body.text);
  assert.ok(texts.includes('Speed check: Later.'), 'the later reply of the session is read');
  assert.deepEqual(h.server.reads, [], 'the session stays unread while its first reply is left');
});

// Hiding the page stops a reading, and the reply it had begun is not lost: on return the page reads it again from its
// beginning, and its session is marked read only after that reading reaches the end.
test('a page hidden during a reply reads it again from its beginning on return, and marks it read only then', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'A new reply.', timestamp: stamp(20)}]);
  await quietFor(h, 1000);
  const readings = () => h.server.liveCreated.filter((body) => body.text === 'Speed check: A new reply.');
  assert.equal(readings().length, 1, 'the reply opened its reading');
  h.sockets.at(-1).emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  await hear(h, QUIET_CHUNK);
  h.controller.pause();
  assert.deepEqual(h.server.reads, [], 'hiding the page does not mark the reply read');
  await h.controller.resume();
  await settle();
  await quietFor(h, 1000);
  assert.equal(readings().length, 2, 'the reply is read again from its beginning');
  h.sockets.at(-1).emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  h.playback.finish();
  await quietFor(h, 3000);
  assert.deepEqual(h.server.reads, ['speed'], 'read to its end, so the session is marked read');
});

// A session that appears after the page starts is read from its first reply, even a reply that came before the first
// poll that saw the session. Its messages before the start are the baseline; the rest are new.
test('a session that appears after the page starts has its reply read, though the reply came before the first poll', async () => {
  const h = build();
  await started(h);
  h.server.rows.push({id: 'child', name: 'Child', task_state: 'open', has_unread: true, parent: CHIEF});
  h.server.events.set('child', [
    {event_index: 5, role: 'user', content: 'Start the check.'},
    {event_index: 120, role: 'web_reply', content: 'Check done.'},
  ]);
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  assert.equal(h.server.liveCreated.some((body) => body.text === 'Child: Check done.'), true, 'the reply is read');
});

// The reading is marked read when the model's audio has played out, not when its last audio arrives: the page still
// plays the tail, and speech in that tail cuts the reply off.
test('a reply is marked read only after the model audio has played out, not when its last audio arrives', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: false, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'A long reply.'}]);
  h.server.rows[1].has_unread = true;
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  const reading = h.sockets.at(-1);
  reading.open();
  reading.emit({event_type: 'interaction.connected', id: 'live-2'});
  reading.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  h.clock.t += 2000;
  await h.controller.tick();
  await settle();
  assert.equal(h.playback.busy(), true);
  assert.deepEqual(h.server.reads, [], 'the reply is not read while its audio still plays');
  h.playback.finish();
  await h.controller.tick();
  await settle();
  assert.deepEqual(h.server.reads, ['speed'], 'the reply is read once its audio has played out');
});

// Only a skip word skips a reply. A cut reply stays queued when the exchange that cut it went on with other words,
// so a skip word said later finds no reply to skip.
test('a skip word said after other words does not skip a reply that an earlier exchange cut off', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  await quietFor(h, 1000);
  const reading = h.sockets.at(-1);
  reading.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  await hear(h, LOUD_CHUNK);
  assert.equal(h.controller.state().queued, 1, 'the cut reply waits for its second reading');
  utterance(h.sockets.at(-1), '我们说点别的', 'u1');
  await settle();
  utterance(h.sockets.at(-1), '跳过', 'u2');
  await settle();
  assert.equal(h.controller.state().queued, 1, 'the cut reply is still queued');
  assert.deepEqual(h.server.reads, [], 'its session stays unread');
});

// A reply that arrives while the page marks its session read is not marked read with it: the page looks again after
// the mark and speaks what it finds.
test('a reply that arrives while its session is being marked read is spoken, not marked read unheard', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  h.server.beforeRead = (id) => {
    const events = h.server.events.get('speed');
    if (id !== 'speed' || events.length > 1) return;
    events.push({event_index: 9, role: 'web_reply', content: 'Late.'});
    h.server.rows[1].has_unread = true;
  };
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  const first = h.sockets.at(-1);
  first.open();
  first.emit({event_type: 'interaction.connected', id: 'live-2'});
  first.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  h.clock.t += 2000;
  h.playback.finish();
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
  assert.equal(h.server.liveCreated.some((body) => body.text === 'Speed check: Late.'), true, 'the late reply is read');
});

// The approval words hold in their traditional forms and in the English form of the recommendation phrase too.
test('an approval word in its traditional or English form is refused, and nothing is sent', async () => {
  const h = build();
  await started(h);
  const texts = ['我们起飛吧', '按推薦吧', 'Let us go with the recommended one'];
  for (const [i, text] of texts.entries()) {
    await proposal(h.sockets[0], text, `c${i}`);
    await settle();
    utterance(h.sockets[0], '对', `u${i}`);
    await settle();
  }
  assert.equal(h.server.chatCalls.length, 0);
  assert.equal(results(h.sockets[0]).filter((result) => result.status === 'refused').length, texts.length);
});

// `count` web replies of one session, from event index `first`, each arriving `at` seconds into the test day.
function replyEvents(first, count, at, prefix = 'r') {
  const list = [];
  for (let i = 0; i < count; i++) {
    list.push({event_index: first + i, role: 'web_reply', content: `${prefix}${first + i}`, timestamp: stamp(at + i)});
  }
  return list;
}

// The fake clock starts at stamp(100), so the page starts then: the older reply is stored before it, the other after it.
test('a reply stored while the start reads the baselines is read, and an older one is not', async () => {
  const h = build();
  h.server.events.set('speed', [
    {event_index: 5, role: 'web_reply', content: 'Before the start.', timestamp: stamp(90)},
    {event_index: 6, role: 'web_reply', content: 'During the start.', timestamp: stamp(120)},
  ]);
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  await pollTwice(h);
  await settle();
  const texts = h.server.liveCreated.map((body) => String(body.text));
  assert.ok(texts.some((text) => text.includes('During the start.')), 'the reply stored during the start is read');
  assert.equal(texts.some((text) => text.includes('Before the start.')), false, 'an older reply is not read');
});

// Two poll rounds: the first reads the tree and queues, the second starts the reading of the next queued reply.
async function pollTwice(h) {
  await h.controller.tick();
  await settle();
  await h.controller.tick();
  await settle();
}

// The next poll comes once the page's poll interval has passed, so the clock moves on first.
async function pollLater(h) {
  h.clock.t += 4100;
  await pollTwice(h);
}

test('a session with 450 new replies is read to its end, and a quiet session beside it still has its reply read', async () => {
  const h = build();
  await started(h, [
    {id: 'big', name: 'Big', task_state: 'open', has_unread: false, parent: null},
    {id: 'quiet', name: 'Quiet', task_state: 'open', has_unread: false, parent: null},
  ]);
  h.server.events.set('big', replyEvents(0, 450, 200, 'Big '));
  h.server.events.set('quiet', replyEvents(0, 1, 150, 'Quiet '));
  h.server.rows[1].has_unread = true;
  h.server.rows[2].has_unread = true;
  await pollTwice(h);
  assert.equal(h.controller.state().queued, 451, 'every reply of the big session is queued, and the quiet one too');
  assert.equal(h.server.liveCreated.find((body) => body.text).text, 'Quiet: Quiet 0', 'the quiet reply arrived first');
});

test('a chief session with 450 new replies is read to its end, and a quiet session beside it still has its reply read', async () => {
  const h = build();
  await started(h, [{id: 'quiet', name: 'Quiet', task_state: 'open', has_unread: false, parent: null}]);
  h.server.events.set(CHIEF, [{event_index: 0, role: 'user', content: 'start', timestamp: stamp(50)},
    ...replyEvents(1, 450, 200, 'Chief ')]);
  h.server.events.set('quiet', replyEvents(0, 1, 150, 'Quiet '));
  h.server.rows[0].has_unread = true;
  h.server.rows[1].has_unread = true;
  await pollTwice(h);
  assert.equal(h.controller.state().queued, 451, 'every reply of the chief session is queued, and the quiet one too');
  assert.equal(h.server.liveCreated.find((body) => body.text).text, 'Quiet: Quiet 0', 'the quiet reply arrived first');
});

test('a session whose read fails is named with its cause; the others are read, and the notice goes after its next good read', async () => {
  const h = build();
  await started(h, [
    {id: 'broken', name: 'Broken', task_state: 'open', has_unread: false, parent: null},
    {id: 'quiet', name: 'Quiet', task_state: 'open', has_unread: false, parent: null},
  ]);
  h.server.events.set('broken', replyEvents(0, 2, 200, 'Broken '));
  h.server.events.set('quiet', replyEvents(0, 1, 150, 'Quiet '));
  h.server.eventsFailure.set('broken', 'the store is unavailable');
  h.server.rows[1].has_unread = true;
  h.server.rows[2].has_unread = true;
  await pollTwice(h);
  assert.equal(h.controller.state().queued, 1, 'the quiet reply is queued while the broken session fails');
  assert.equal(h.ui.notice, 'Could not read Broken: the store is unavailable. Retrying.', 'the notice names the session and the cause');
  h.server.eventsFailure.delete('broken');
  await pollLater(h);
  assert.equal(h.controller.state().queued, 3, 'the broken session is read again on the next poll');
  assert.equal(h.ui.notice, null, 'the notice goes after the next good read');
});

test('a session first seen after the start with 450 messages takes its baseline from its older messages, with no cap', async () => {
  const h = build();
  await started(h);
  const history = replyEvents(0, 30, 10, 'old ');
  history.push(...replyEvents(30, 420, 100, 'late '));
  h.server.events.set('late', history);
  h.server.rows.push({id: 'late', name: 'Late', task_state: 'open', has_unread: true, parent: null});
  await pollTwice(h);
  assert.equal(h.controller.state().queued, 420, 'the replies after the baseline, which lies below the newest 400 messages, are queued');
  assert.equal(h.server.liveCreated.find((body) => body.text).text, 'Late: late 30', 'the first of them is read first');
});

test('a session whose first read fails takes its baseline at the next poll, and its replies are read then', async () => {
  const h = build();
  await started(h);
  h.server.events.set('newcomer', replyEvents(0, 1, 150, 'Hello '));
  h.server.eventsFailure.set('newcomer', 'the store is unavailable');
  h.server.rows.push({id: 'newcomer', name: 'Newcomer', task_state: 'open', has_unread: true, parent: null});
  await h.controller.tick();
  await settle();
  assert.match(h.ui.notice, /Could not read Newcomer: the store is unavailable/);
  assert.equal(h.controller.state().queued, 0);
  h.server.eventsFailure.delete('newcomer');
  await pollLater(h);
  assert.equal(h.ui.notice, null);
  assert.equal(h.server.liveCreated.find((body) => body.text).text, 'Newcomer: Hello 0');
});

test('a reply whose read mark fails is named, and the next poll marks its session read', async () => {
  const h = build();
  await started(h, [{id: 'marked', name: 'Marked', task_state: 'open', has_unread: false, parent: null}]);
  h.server.events.set('marked', [{event_index: 6, role: 'web_reply', content: 'A reply.', timestamp: stamp(150)}]);
  h.server.rows[1].has_unread = true;
  await pollTwice(h);
  const reading = h.sockets.at(-1);
  reading.open();
  reading.emit({event_type: 'interaction.connected', id: 'live-2'});
  reading.emit({event_type: 'output.audio.append', data: SPEECH_CHUNK});
  h.clock.t += 2000;
  h.playback.finish();
  h.server.readFailure = 'the mark is refused';
  await h.controller.tick();
  await settle();
  assert.match(h.ui.notice, /Could not read Marked: the mark is refused/);
  assert.deepEqual(h.server.reads, [], 'no mark is stored while the server refuses it');
  h.server.readFailure = null;
  h.clock.t += 4100;
  await h.controller.tick();
  await settle();
  assert.deepEqual(h.server.reads, ['marked'], 'the next poll marks the session read');
  assert.equal(h.ui.notice, null, 'the notice goes once the mark is stored');
});

test('the relay URL follows the page origin and carries the access key only when one is stored', () => {
  const h = build();
  assert.equal(h.context.talkRelayUrl('https://app.test', '/ws/talk/relay', 'a b&c'),
    'wss://app.test/ws/talk/relay?token=a%20b%26c');
  assert.equal(h.context.talkRelayUrl('http://127.0.0.1:8080', '/ws/talk/relay', null),
    'ws://127.0.0.1:8080/ws/talk/relay');
});

test('on the relay path the page connects to the relay with the access key and no token', async () => {
  const h = build();
  h.server.relayMode = true;
  await started(h);
  assert.equal(h.sockets[0].url, 'wss://app.test/ws/talk/relay?token=access-key');
  assert.deepEqual(h.sockets[0].sent[0], {event_type: 'interaction.connect', id: 'live-1'});
  assert.equal(h.ui.states.at(-1), 'listening');
});

test('on the relay path the page streams silence while it waits for the model to reply', async () => {
  const h = build();
  h.server.relayMode = true;
  await started(h);
  const before = h.sockets[0].sent.length;
  await quietFor(h, 3000);
  const frames = h.sockets[0].sent.slice(before).filter((frame) => frame.event_type === 'input.audio.append');
  assert.ok(frames.length >= 25, `${frames.length} audio frames in 3 s of waiting`);
  assert.ok(frames.every((frame) => Buffer.from(frame.data, 'base64').every((byte) => byte === 0)),
    'every frame is silence while no reply comes');
});

test('a restart close (1012) while listening reconnects with no notice, and the next connection carries the talk so far', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], 'the first thing I said', 'u1');
  // A refused call answers the words, so nothing is unsent when the connection restarts.
  await proposal(h.sockets[0], 'Take off.');
  const notices = h.ui.notices.length;
  const reports = h.reports.length;
  h.sockets[0].close(1012);
  await settle();
  assert.equal(h.ui.notices.length, notices, 'the user hears no notice');
  assert.equal(h.reports.length, reports, 'no error is reported');
  assert.equal(h.controller.state().connected, false);
  // The first chunk only sets the noise floor, so a quiet chunk comes before the speech.
  h.mic.feed(false);
  h.mic.feed(true);
  await settle();
  const reopened = h.sockets.at(-1);
  reopened.open();
  reopened.emit({event_type: 'interaction.connected', id: 'live-2'});
  await settle();
  assert.equal(h.server.liveCreated.length, 2, 'the next speech opens one new session');
  assert.ok(h.server.liveCreated[1].context.includes('the first thing I said'),
    'the new session carries the talk so far');
});

test('a restart close (1012) during a reading reads the reply again, with no notice', async () => {
  const h = build();
  await started(h, [{id: 'speed', name: 'Speed check', task_state: 'open', has_unread: true, parent: null}]);
  h.server.events.set('speed', [{event_index: 6, role: 'web_reply', content: 'First.'}]);
  await quietFor(h, 1000);
  const reading = h.sockets.at(-1);
  const notices = h.ui.notices.length;
  reading.close(1012);
  await settle();
  assert.equal(h.ui.notices.length, notices, 'the user hears no notice');
  assert.equal(h.controller.state().queued, 1, 'the cut reply waits for its second reading');
  await quietFor(h, 3000);
  const again = h.server.liveCreated.filter((body) => body.text === 'Speed check: First.');
  assert.equal(again.length, 2, 'the reply is read again, from its beginning');
  assert.deepEqual(h.server.reads, [], 'the reply is not marked read before it is spoken');
});

test('any other close keeps the connection-dropped notice', async () => {
  const h = build();
  await started(h);
  h.sockets[0].close(1006);
  await settle();
  assert.ok(h.ui.notice.includes(noticeText(h, 'connectionDropped')), 'the page says the connection dropped');
});

test('an error or a hidden page under unfinished words reports their loss once', async () => {
  const h = build();
  await started(h);
  speaking(h.sockets[0], ['move the speed check']);
  const failed = await heardAfter(h, () => h.sockets[0].emit({event_type: 'error', error: {message: 'synthetic'}}));
  assert.deepEqual(failed.cues, ['notice']);
  assert.equal(failed.notices.length, 1);
  assert.ok(failed.notices[0].includes(noticeText(h, 'notSent')), 'the one notice says the words were not sent');

  const hidden = build();
  await started(hidden);
  speaking(hidden.sockets[0], ['move the speed check']);
  assert.deepEqual(await heardAfter(hidden, () => hidden.controller.pause()), {cues: [], notices: []});
  const back = await heardAfter(hidden, () => hidden.controller.resume());
  assert.deepEqual(back.cues, ['notice']);
  assert.ok(back.notices[0].includes(noticeText(hidden, 'notSent')), 'the return says the words were not sent');
});

// The sounds and the notices that `act` adds.
async function heardAfter(h, act) {
  const cues = h.cues.length;
  const notices = h.ui.notices.length;
  act();
  await settle();
  return {cues: h.cues.slice(cues), notices: h.ui.notices.slice(notices)};
}

test('a yes with nothing waiting sounds the notice and says it sent nothing, whole or in several deltas', async () => {
  for (const pieces of [['对。'], ['ye', 's', '.']]) {
    const h = build();
    await started(h);
    const heard = await heardAfter(h, () => utterance(h.sockets[0], pieces));
    assert.deepEqual(heard, {cues: ['notice'], notices: [noticeText(h, 'yesSentNothing')]}, JSON.stringify(pieces));
    assert.equal(h.server.chatCalls.length, 0);
  }
});

test('a yes after a refused message says it sent nothing; the refusal keeps its own sound and notice', async () => {
  const h = build();
  await started(h);
  const refusal = await heardAfter(h, () => proposal(h.sockets[0], 'Take off now.'));
  assert.deepEqual(refusal, {cues: ['notice'], notices: [noticeText(h, 'refused')]});
  const heard = await heardAfter(h, () => utterance(h.sockets[0], '对'));
  assert.deepEqual(heard, {cues: ['notice'], notices: [noticeText(h, 'yesSentNothing')]});
});

test('a yes begun before the message appeared says it is still waiting, and the next yes sends it', async () => {
  for (const pieces of [['yes'], ['y', 'es']]) {
    const h = build();
    await started(h);
    speaking(h.sockets[0], pieces, 'u1');
    await proposal(h.sockets[0], 'Move it to another machine.');
    const early = await heardAfter(h, () => ended(h.sockets[0], 'u1'));
    assert.deepEqual(early, {cues: ['notice'], notices: [noticeText(h, 'yesStillWaiting')]});
    assert.equal(h.server.chatCalls.length, 0);
    assert.equal(h.controller.state().proposal.text, 'Move it to another machine.');
    const sent = await heardAfter(h, () => utterance(h.sockets[0], '对', 'u2'));
    assert.deepEqual(sent, {cues: ['accepted'], notices: [noticeText(h, 'accepted')]});
    assert.equal(h.server.chatCalls.length, 1);
  }
});

test('words that only contain a yes word give no notice', async () => {
  const h = build();
  await started(h);
  for (const [i, said] of ['yes but not now', '对不起', '不对劲'].entries()) {
    const heard = await heardAfter(h, () => utterance(h.sockets[0], said, `u${i}`));
    assert.deepEqual(heard, {cues: [], notices: []}, said);
  }
});

// A refusal is judged as a whole utterance. The model may pass it on through its call, before or after the utterance ends.
test('a refusal ends the waiting message with one notice and one sound, and is never proposed', async () => {
  for (const [said, call] of [['不对。', null], ['No.', 'before'], ['先别发', 'after'], ["Don't send it.", 'after']]) {
    const h = build();
    await started(h);
    await proposal(h.sockets[0], 'Move it to another machine.');
    speaking(h.sockets[0], [said]);
    if (call === 'before') await proposal(h.sockets[0], said, 'c2');
    ended(h.sockets[0]);
    if (call === 'after') await proposal(h.sockets[0], said, 'c2');
    await after(h, 7000);
    utterance(h.sockets[0], 'Yes.', 'u2');
    await settle();
    assert.deepEqual(h.server.spoken, ['Move it to another machine.'], said);
    assert.deepEqual(h.server.chatCalls, [], said);
    assert.equal(h.ui.notices[0], noticeText(h, 'notSent'), said);
    assert.deepEqual(h.cues, ['notice', 'notice'], `${said}: the refusal's sound, then the late yes's`);
  }
});

test('a refusal with no message waiting says once that nothing was taken, whenever the model calls', async () => {
  for (const call of ['before', 'after']) {
    const h = build();
    await started(h);
    speaking(h.sockets[0], ['算了']);
    if (call === 'before') await proposal(h.sockets[0], '算了');
    ended(h.sockets[0]);
    if (call === 'after') await proposal(h.sockets[0], '算了');
    await after(h, 7000);
    assert.deepEqual(h.server.spoken, [], call);
    assert.deepEqual(h.ui.notices, [noticeText(h, 'nothingTaken')], call);
    assert.deepEqual(h.cues, ['notice'], call);
  }
});

test('a longer sentence that holds a refusal word is a message', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], '不对，是昨天的测速');
  await after(h, 7000);
  assert.deepEqual(h.server.spoken, ['不对，是昨天的测速']);
});

// A misheard yes reaches the page as one other word. Proposing it would ask the person to confirm a message nobody
// said.
// Moves the clock `ms` on and lets the page act once.
async function after(h, ms) {
  h.clock.t += ms;
  await h.controller.tick();
  await settle();
}

// Microphone chunks of loud or quiet audio, 100 ms each. The detector learns the noise floor from its quiet chunks.
function sound(h, loud, chunks) {
  for (let i = 0; i < chunks; i++) {
    h.clock.t += CHUNK_MS;
    h.mic.feed(loud);
  }
}

test('one word that led to no call is never proposed: a waiting message it ended gets one notice and one sound', async () => {
  for (const word of ['在', 'Yeah.']) {
    const h = build();
    await started(h);
    await proposal(h.sockets[0], 'Move it to another machine.');
    utterance(h.sockets[0], word);
    await after(h, 7000);
    assert.deepEqual(h.server.spoken, ['Move it to another machine.'], word);
    assert.equal(h.ui.notice, noticeText(h, 'notSent'), word);
    assert.deepEqual(h.cues, ['notice'], word);
  }
});

test('one word with no message waiting is not proposed, and the page says once that nothing was taken', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], '在');
  await after(h, 7000);
  assert.deepEqual(h.server.spoken, []);
  assert.equal(h.ui.notice, noticeText(h, 'nothingTaken'));
  assert.deepEqual(h.cues, ['notice']);
});

// The transcript can be later than the connection's quiet window: not begun, or begun and not finished.
test('a connection that closes on words with no finished transcript says once that they were not sent', async () => {
  for (const begun of [false, true]) {
    const h = build();
    await started(h);
    sound(h, false, 1);
    sound(h, true, 10);
    if (begun) speaking(h.sockets[0], ['Has that']);
    sound(h, false, 8);
    await after(h, 9000);
    assert.equal(h.sockets[0].closed, true, `begun ${begun}`);
    assert.equal(h.ui.notice, noticeText(h, 'notSent'), `begun ${begun}`);
    assert.deepEqual(h.cues, ['notice'], `begun ${begun}`);
  }
});

test('a short bump, and speech whose transcript finished, leave a quiet close silent', async () => {
  for (const loud of [3, 10]) {
    const h = build();
    await started(h);
    sound(h, false, 1);
    sound(h, true, loud);
    if (loud > 3) {
      utterance(h.sockets[0], '跳过一下这个');
      await proposal(h.sockets[0], 'Take off now.');
    }
    const cues = h.cues.length;
    sound(h, false, 8);
    await after(h, 9000);
    assert.equal(h.sockets[0].closed, true);
    assert.equal(h.cues.length, cues);
  }
});

test('a skip word with no reply to skip says that nothing was taken', async () => {
  const h = build();
  await started(h);
  utterance(h.sockets[0], 'next');
  assert.equal(h.ui.notice, noticeText(h, 'nothingTaken'));
  assert.deepEqual(h.cues, ['notice']);
});

// A talk whose quiet connection has closed, so the next speech opens one.
async function quietClosed() {
  const h = build();
  await started(h);
  h.clock.t += 8500;
  await h.controller.tick();
  return h;
}

// Feeds one 100 ms chunk per level. The first byte pair of each sent frame tells which chunk it was.
async function chunks(h, levels) {
  for (const level of levels) {
    h.clock.t += CHUNK_MS;
    h.mic.onChunk(new Float32Array(CHUNK_SAMPLES).fill(level), 16000);
  }
  await settle();
}

async function wait(h, ms) {
  h.clock.t += ms;
  h.controller.tick();
  await settle();
}

function sentLevels(socket) {
  return socket.sent.filter((frame) => frame.event_type === 'input.audio.append')
    .map((frame) => Math.round(Buffer.from(frame.data, 'base64').readInt16LE(0) / 327.67));
}

function refuseSocket(socket) {
  socket.open();
  socket.emit({event_type: 'error', error: {message: 'another client is already connected'}});
}

async function connect(socket) {
  socket.open();
  socket.emit({event_type: 'interaction.connected', id: 'live'});
  await settle();
}

const FIRST_WORDS = [0, 0.1, 0.2, 0.3];
const LATER_WORDS = [0.4, 0.5];
const ALL_WORDS = [0, 10, 20, 30, 40, 50];

test('words said while a connection opens survive a refusal, a close and no answer, and arrive once and in order',
  async () => {
    const failures = {
      refusal: async (h) => refuseSocket(h.sockets[1]),
      close: async (h) => h.sockets[1].close(1006),
      restartClose: async (h) => h.sockets[1].close(1012),
      noAnswer: async (h) => wait(h, 10100),
    };
    for (const [name, fail] of Object.entries(failures)) {
      const h = await quietClosed();
      await chunks(h, FIRST_WORDS);
      const notices = h.ui.notices.length;
      await fail(h);
      await settle();
      assert.equal(h.ui.states.at(-1), 'connecting', name);
      assert.equal(h.sockets[1].closed, true, name);
      await chunks(h, LATER_WORDS);
      await wait(h, 1100);
      assert.equal(h.sockets.length, 3, `${name}: one new attempt, with no new speech`);
      await connect(h.sockets[2]);
      assert.deepEqual(sentLevels(h.sockets[2]), ALL_WORDS, name);
      assert.deepEqual(sentLevels(h.sockets[1]), [], name);
      assert.equal(h.ui.states.at(-1), 'listening', name);
      assert.deepEqual([h.ui.notices.length, h.cues], [notices, []], name);
    }
  });

test('a failed session request and two refusals in a row are retried with the same words', async () => {
  const h = await quietClosed();
  h.server.voiceFailure = 502;
  await chunks(h, FIRST_WORDS);
  h.server.voiceFailure = null;
  await chunks(h, LATER_WORDS);
  await wait(h, 1100);
  refuseSocket(h.sockets[1]);
  await wait(h, 2100);
  refuseSocket(h.sockets[2]);
  await wait(h, 4100);
  assert.equal(h.sockets.length, 4);
  await connect(h.sockets[3]);
  assert.deepEqual(sentLevels(h.sockets[3]), ALL_WORDS);
  assert.deepEqual(h.cues, []);
});

test('after 20 s without a ready connection one notice and one sound say the words were not sent, and they are dropped',
  async () => {
    const h = await quietClosed();
    await chunks(h, [0, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5]);
    const notices = h.ui.notices.length;
    for (let t = 0; t < 21000; t += 500) {
      const socket = h.sockets.at(-1);
      if (!socket.closed) refuseSocket(socket);
      await wait(h, 500);
    }
    assert.deepEqual(h.cues, ['notice']);
    assert.equal(h.ui.notices.length, notices + 1);
    assert.ok(h.ui.notice.includes(noticeText(h, 'notSent')));
    assert.equal(h.ui.states.at(-1), 'offline');
    assert.ok(h.sockets.every((socket) => socket.closed));
    const tried = h.sockets.length;
    await wait(h, 30000);
    assert.equal(h.sockets.length, tried, 'no retry after giving up');
    // The first quiet chunks end the old speech, so the next loud one begins a new one.
    await chunks(h, [0, 0, 0, 0, 0, 0, 0, 0, 0.7]);
    assert.equal(h.sockets.length, tried + 1);
    await connect(h.sockets.at(-1));
    assert.ok(sentLevels(h.sockets.at(-1)).every((level) => level !== 50), 'the old words are not sent');
  });

test('ending the talk during the wait between attempts says the words were not sent, and nothing retries', async () => {
  const h = await quietClosed();
  await chunks(h, [0, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5]);
  refuseSocket(h.sockets[1]);
  h.controller.stop();
  await wait(h, 30000);
  assert.equal(h.sockets.length, 2);
  assert.deepEqual(h.cues, ['notice']);
  assert.equal(h.ui.notice, noticeText(h, 'notSent'));
});

test('a 4xx answer to the session request gives its notice at once and is not retried', async () => {
  const h = await quietClosed();
  h.server.voiceFailure = 403;
  await chunks(h, FIRST_WORDS);
  assert.ok(h.ui.notice.includes(noticeText(h, 'tokenFailed')));
  assert.deepEqual(h.cues, ['notice']);
  const asked = h.reports.length;
  await wait(h, 30000);
  assert.equal(h.reports.length, asked);
  assert.equal(h.sockets.length, 1);
});
