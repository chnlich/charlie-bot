// The frames of the trial's live service (Google's bidirectional socket). The server builds the setup frame; the page
// sends it first, then the person's audio between an activity start and an activity end, a back result as text, and
// silence outside the marks while nothing else goes.

// What the front is told beside a result's text. Without it, the front takes what a result asks of the person as
// its own errand. The first telling also drops what the front has already told from the status list. A result handed
// over `again` was cut off, and with that the front would take the cut telling for a complete one. The `rest` of one
// is asked for when the front's telling stopped by itself (talk-trial-telling.js). `first` and `again` hand over whole
// texts, two of which the front may merge into one sentence, so both ask it to tell them apart.
// The rules of the front (prompts/talk_front.md) and the notes below name the person `{user_name}`. `name` is the
// host's `ui.user_name`; without one the text says 「用户」, with no space around it. trial.rs fills the rules the same way.
const talkTrialFillName = (text, name) => (name
  ? text.replaceAll('{user_name}', () => name)
  : text.replaceAll(/ ?\{user_name\} ?/g, '用户'));
const TALK_TRIAL_HIS_ERRANDS = '要做的事都得他自己做，你别说你去做';
const TALK_TRIAL_APART = '几条就分几句讲，每条说出它自己的名字和数字，像的也不合成一句。';
const TALK_TRIAL_FIRST = '（你刚才已经讲过的部分别再讲，只讲没讲过的；全都讲过了，就只说一句没有别的新消息。'
  + `${TALK_TRIAL_APART}里面的“你”是 {user_name}，${TALK_TRIAL_HIS_ERRANDS}）`;
const TALK_TRIAL_REST = '（下面这段你刚才讲到一半就停了。接着把还没讲到的讲完，讲过的别重复。'
  + `里面的“你”是 {user_name}，${TALK_TRIAL_HIS_ERRANDS}）`;
const TALK_TRIAL_AGAIN = `（把下面这段讲给 {user_name} 听。${TALK_TRIAL_APART}里面的“你”是他，${TALK_TRIAL_HIS_ERRANDS}）`;

const talkTrialFrames = {
  audio: (pcm16Base64) => JSON.stringify({realtimeInput: {audio: {data: pcm16Base64, mimeType: 'audio/pcm;rate=16000'}}}),
  // 0.1 s of silence, which keeps a quiet session open.
  silence: () => talkTrialFrames.audio(talkFloatToPcm16Base64(new Float32Array(TALK_MIC_RATE / 10))),
  activityStart: () => JSON.stringify({realtimeInput: {activityStart: {}}}),
  activityEnd: () => JSON.stringify({realtimeInput: {activityEnd: {}}}),
  // `texts` are one handover, oldest first, each under its own mark; `form` is 'first', 'again' or 'rest'.
  result: (texts, form, userName) => {
    const note = {first: TALK_TRIAL_FIRST, again: TALK_TRIAL_AGAIN, rest: TALK_TRIAL_REST}[form];
    return JSON.stringify({realtimeInput: {
      text: `[回音]${talkTrialFillName(note, userName)}` + texts.join('\n[回音]')}});
  },
};

// One server frame as the events the page acts on, with the frame itself: `events` is empty for a frame the page
// does not use. The frame lets the client tell a service-content message from the rest.
function talkTrialParse(raw) {
  const frame = JSON.parse(typeof raw === 'string' ? raw : new TextDecoder().decode(raw));
  const events = [];
  if (frame.setupComplete) events.push({type: 'ready'});
  if (frame.goAway) events.push({type: 'reconnect'});
  if (frame.error) events.push({type: 'error', detail: frame.error});
  const content = frame.serverContent;
  if (!content) return {frame, events};
  if (content.interrupted) events.push({type: 'interrupted'});
  const heard = content.inputTranscription?.text;
  if (heard) events.push({type: 'heard', text: heard});
  for (const part of content.modelTurn?.parts || []) {
    if (part.inlineData) events.push({type: 'audio', data: part.inlineData.data});
  }
  const said = content.outputTranscription?.text;
  if (said) events.push({type: 'said', text: said});
  if (content.turnComplete) events.push({type: 'turnComplete'});
  return {frame, events};
}
