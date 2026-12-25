// The frames of the trial's live service (Google's bidirectional socket). The server builds the setup frame; the page
// sends it first, then the person's audio between an activity start and an activity end, and a back result as text.
// The server's relay adds `talkTranscript` frames of its own (talk-trial-lines.js).

const talkTrialFrames = {
  audio: (pcm16Base64) => JSON.stringify({realtimeInput: {audio: {data: pcm16Base64, mimeType: 'audio/pcm;rate=16000'}}}),
  activityStart: () => JSON.stringify({realtimeInput: {activityStart: {}}}),
  activityEnd: () => JSON.stringify({realtimeInput: {activityEnd: {}}}),
  result: (text) => JSON.stringify({realtimeInput: {text: `[后台结果] ${text}`}}),
};

// One server frame as the events the page acts on, with the frame itself: `events` is empty for a frame the page
// does not use. The frame lets the client tell a service-content message from the rest.
function talkTrialParse(raw) {
  const frame = JSON.parse(typeof raw === 'string' ? raw : new TextDecoder().decode(raw));
  const events = [];
  if (frame.setupComplete) events.push({type: 'ready'});
  if (frame.goAway) events.push({type: 'reconnect'});
  if (frame.error) events.push({type: 'error', detail: frame.error});
  if (frame.talkTranscript) events.push({type: 'transcript', text: frame.talkTranscript.text});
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
