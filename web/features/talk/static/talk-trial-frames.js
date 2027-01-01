// The frames of the trial's live service (Google's bidirectional socket). The server builds the setup frame; the page
// sends it first, then the person's audio between an activity start and an activity end, text the front is to speak to,
// silence outside the marks while nothing else goes, and a changed instruction.

// The heading of the recent talk at the end of the instruction (talk/facts.rs). The setup of a reconnect carries it,
// a new talk's does not.
const TALK_TRIAL_RECENT = '【最近的对话】';

const talkTrialFrames = {
  audio: (pcm16Base64) => JSON.stringify({realtimeInput: {audio: {data: pcm16Base64, mimeType: 'audio/pcm;rate=16000'}}}),
  // The length of the audio an audio frame holds, and 0 for a mark: base64 has four characters for three bytes, and
  // 16 kHz PCM16 has 32 bytes a millisecond.
  audioMs: (frame) => Math.max(0, frame.length - talkTrialAudioChars) * 3 / 4 / 32,
  // 0.1 s of silence, which keeps a quiet session open.
  silence: () => talkTrialFrames.audio(talkFloatToPcm16Base64(new Float32Array(TALK_MIC_RATE / 10))),
  activityStart: () => JSON.stringify({realtimeInput: {activityStart: {}}}),
  activityEnd: () => JSON.stringify({realtimeInput: {activityEnd: {}}}),
  // Text that the front answers at once, in a turn of its own: the opening note, or a text of the back.
  opening: () => JSON.stringify({realtimeInput: {text: '[开场]'}}),
  result: (words) => JSON.stringify({realtimeInput: {text: `[回音]${words}`}}),
  // Replaces the front's instruction while it speaks or listens: no sound comes of it, and its next answer reads it.
  instruction: (text) => JSON.stringify({contextUpdate: {systemInstruction: {parts: [{text}]}}}),
};

// The characters of an audio frame around its data.
const talkTrialAudioChars = talkTrialFrames.audio('').length;

// One server frame as the events the page acts on, with the frame itself: `events` is empty for a frame the page
// does not use. The frame lets the client tell a service-content message from the rest.
function talkTrialParse(raw) {
  const frame = JSON.parse(typeof raw === 'string' ? raw : new TextDecoder().decode(raw));
  const events = [];
  if (frame.setupComplete) events.push({type: 'ready'});
  if (frame.goAway) events.push({type: 'reconnect'});
  if (frame.error) events.push({type: 'error', detail: frame.error});
  // The relay kept the newest utterance from the service: it is another voice (the speaker gate).
  if (frame.talkRelay?.dropped) events.push({type: 'dropped'});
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
